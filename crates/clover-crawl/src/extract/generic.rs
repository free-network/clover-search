//! Generic extractor for app-owned contracts (code hash in the app map) that have no
//! dedicated extractor.
//!
//! The state is decoded as JSON, else as CBOR (a whole map or array), and its
//! human-readable strings are collected; keys named like a title (`title`, `subject`,
//! `name`, `display_name`, `slug`) pick the title. 32-byte binary values (CBOR byte
//! strings, arrays of 32 small integers) become candidate ids. A state that is
//! neither yields its UTF-8 text runs of 4+ words. The raw bytes always go through
//! the link scanner. One doc per contract, linking to the app's site; none if no
//! text was found.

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

pub fn extract(contract_id: &str, app_site_id: &str, app_label: &str, state: &[u8]) -> Extracted {
    let mut links = LinkSet::new(contract_id);
    links.scan(state);
    let mut c = Collector::default();
    if let Ok(v) = serde_json::from_slice::<Json>(state) {
        c.json(None, &v, &mut links);
    } else if let Some(v) = whole_cbor(state) {
        c.cbor(None, &v, &mut links);
    } else {
        c.text_runs(state);
    }
    let docs = c.into_doc(contract_id, app_site_id, app_label).into_iter().collect();
    Extracted { docs, ..links.into_extracted() }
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

#[derive(Default)]
struct Collector {
    /// Best title-key string so far, with its rank in [`TITLE_KEYS`].
    title: Option<(usize, String)>,
    strings: Vec<String>,
    seen: HashSet<String>,
}

impl Collector {
    fn json(&mut self, key: Option<&str>, v: &Json, links: &mut LinkSet) {
        match v {
            Json::String(s) => self.string(key, s),
            Json::Array(a) => {
                let bytes: Option<Vec<u8>> = a.iter().map(|x| u8::try_from(x.as_u64()?).ok()).collect();
                match bytes.as_deref().map(<[u8; 32]>::try_from) {
                    Some(Ok(k)) => links.add_candidate_key(&k),
                    _ => a.iter().for_each(|x| self.json(key, x, links)),
                }
            }
            Json::Object(m) => m.iter().for_each(|(k, x)| self.json(Some(k), x, links)),
            Json::Null | Json::Bool(_) | Json::Number(_) => {}
        }
    }

    fn cbor(&mut self, key: Option<&str>, v: &Cbor, links: &mut LinkSet) {
        match v {
            Cbor::Text(s) => self.string(key, s),
            Cbor::Bytes(b) => {
                if let Ok(k) = <[u8; 32]>::try_from(&b[..]) {
                    links.add_candidate_key(&k);
                }
            }
            Cbor::Array(a) => {
                let bytes: Option<Vec<u8>> =
                    a.iter().map(|x| u8::try_from(x.as_integer()?).ok()).collect();
                match bytes.as_deref().map(<[u8; 32]>::try_from) {
                    Some(Ok(k)) => links.add_candidate_key(&k),
                    _ => a.iter().for_each(|x| self.cbor(key, x, links)),
                }
            }
            Cbor::Map(m) => {
                for (k, x) in m {
                    match k {
                        Cbor::Text(k) => self.cbor(Some(k), x, links),
                        _ => {
                            self.cbor(None, k, links);
                            self.cbor(None, x, links);
                        }
                    }
                }
            }
            Cbor::Tag(_, inner) => self.cbor(key, inner, links),
            _ => {}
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
        for run in text.split(|c: char| c == char::REPLACEMENT_CHARACTER || (c.is_control() && !c.is_whitespace())) {
            let run = normalize(run);
            if run.split(' ').filter(|w| w.chars().any(char::is_alphabetic)).count() >= 4 {
                self.push(run);
            }
        }
    }

    fn push(&mut self, s: String) {
        if self.seen.insert(s.clone()) {
            self.strings.push(s);
        }
    }

    fn into_doc(self, contract_id: &str, app_site_id: &str, app_label: &str) -> Option<Doc> {
        let head = self.title.map(|(_, t)| t).or_else(|| self.strings.first().cloned())?;
        let (title, fits) = match cut(&head, MAX_TITLE) {
            Some(short) => (short, false),
            None => (head.clone(), true),
        };
        // A title that fits is not repeated in the text; a cut one keeps its full string there.
        let text = self.strings.iter().filter(|s| !(fits && **s == head)).cloned().collect::<Vec<_>>().join(" ");
        Some(Doc {
            item_key: contract_id.to_owned(),
            kind: DocKind::Page,
            title: format!("{app_label}: {title}"),
            text,
            link: format!("freenet:{app_site_id}/"),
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
    letters > 0 && letters * 2 >= n && n <= MAX_WORD && !t.contains("://") && !t.starts_with("freenet:")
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::Discovered;

    const OWN: &str = "raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv";
    const SITE: &str = "BQSfdAxj696VenpLbU549RUmHCwETkGmtAJaGfZMHyfS";
    const OTHER: &str = "E4m5WbaC4cdbpDjL82WfYUnrM9iMnfaaN8Tsn7UHPMjZ";

    fn run(state: &[u8]) -> Extracted {
        extract(OWN, SITE, "Freefold", state)
    }

    #[test]
    fn generic_json_post() {
        let state = serde_json::json!({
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
                "a2": { "body": "Second post with enough words", "key": (vec![7u8; 32]), "title": "Ignored second" },
            }
        });
        let out = run(state.to_string().as_bytes());
        let [d] = &out.docs[..] else { panic!("{:#?}", out.docs) };
        assert_eq!(d.title, "Freefold: Hello Freenet");
        assert_eq!(
            d.text,
            "Freenet is a peer to peer platform, read more at freenet:E4m5WbaC4cdbpDjL82WfYUnrM9iMnfaaN8Tsn7UHPMjZ \
             Second post with enough words"
        );
        assert_eq!((d.item_key.as_str(), d.link.as_str(), d.kind), (OWN, &*format!("freenet:{SITE}/"), DocKind::Page));
        let link = Discovered { id: OTHER.into(), candidate: false };
        let id = Discovered { id: "4iHVwavsPRixRHtdgEPQFmidW97VutPU43mnd1Q8kjCh".into(), candidate: true };
        let key = Discovered { id: bs58::encode([7u8; 32]).into_string(), candidate: true };
        assert_eq!(out.discovered, vec![link, id, key]);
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
        assert_eq!(out.discovered, vec![Discovered { id: bs58::encode(key).into_string(), candidate: true }]);
        let [d] = &out.docs[..] else { panic!("{:#?}", out.docs) };
        assert_eq!((d.title.as_str(), d.text.as_str()), ("Freefold: Bob", ""));

        // Only binary data and no strings: candidates but no doc.
        let mut state = Vec::new();
        ciborium::into_writer(&Cbor::Array(vec![Cbor::Bytes(key.to_vec())]), &mut state).unwrap();
        let out = run(&state);
        assert!(out.docs.is_empty());
        assert_eq!(out.discovered.len(), 1);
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
        let [d] = &out.docs[..] else { panic!("{:#?}", out.docs) };
        let long = long.trim();
        // The first run is the title, cut at a word boundary; its full text stays in the text.
        assert_eq!(d.title, format!("Freefold: {}…", &long[..79]));
        assert_eq!(d.text, format!("{long} this is a readable sentence"));
        assert!(out.discovered.is_empty());
        assert!(run(&[0xff, 0x00, 0x01, 0xfe]).docs.is_empty());
    }
}

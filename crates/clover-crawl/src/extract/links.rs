//! Link scanner shared by extractors: finds contract ids in arbitrary bytes.
//!
//! Link patterns (`freenet:<id>`, `freenet://<id>`, `/v1/contract/web/<id>`,
//! `/v2/contract/web/<id>`, `freenet.org/open#<id>`) yield confirmed links.
//! Bare base58 strings that decode to exactly 32 bytes yield candidates.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::bytes::Regex;

use super::Discovered;

/// ponytail: at most this many candidates per source contract, so a minified
/// bundle full of random keys can't flood the frontier.
pub const MAX_CANDIDATES: usize = 200;

static LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:freenet:(?://)?|/v[12]/contract/web/|freenet\.org/open#)([1-9A-HJ-NP-Za-km-z]{32,44})",
    )
    .unwrap()
});

/// Maximal ASCII alphanumeric runs; base58 ids are checked on each run so an id
/// is never taken from the middle of a longer token.
static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[0-9A-Za-z]+").unwrap());

/// Deduplicated ids found in one source contract.
pub struct LinkSet {
    own_id: String,
    index: HashMap<String, usize>,
    found: Vec<Discovered>,
    candidates: usize,
}

impl LinkSet {
    /// `own_id` is the contract being extracted; it is never reported.
    pub fn new(own_id: &str) -> Self {
        Self {
            own_id: own_id.to_owned(),
            index: HashMap::new(),
            found: Vec::new(),
            candidates: 0,
        }
    }

    /// Scans `bytes` for link patterns and bare base58 ids.
    pub fn scan(&mut self, bytes: &[u8]) {
        for cap in LINK.captures_iter(bytes) {
            let m = cap.get(1).unwrap();
            // The id must end at a token boundary, not inside a longer word.
            if bytes.get(m.end()).is_some_and(u8::is_ascii_alphanumeric) {
                continue;
            }
            self.add(m.as_bytes(), false);
        }
        for m in WORD.find_iter(bytes) {
            if (32..=44).contains(&m.len()) {
                self.add(m.as_bytes(), true);
            }
        }
    }

    pub fn into_vec(self) -> Vec<Discovered> {
        self.found
    }

    fn add(&mut self, raw: &[u8], candidate: bool) {
        // Both regexes only match ASCII.
        let id = std::str::from_utf8(raw).unwrap();
        if id == self.own_id || !is_contract_id(id) {
            return;
        }
        if let Some(&i) = self.index.get(id) {
            // A confirmed link upgrades an earlier candidate.
            if !candidate && self.found[i].candidate {
                self.found[i].candidate = false;
                self.candidates -= 1;
            }
            return;
        }
        if candidate {
            if self.candidates >= MAX_CANDIDATES {
                return;
            }
            self.candidates += 1;
        }
        self.index.insert(id.to_owned(), self.found.len());
        self.found.push(Discovered { id: id.to_owned(), candidate });
    }
}

/// True if `s` is base58 (Bitcoin alphabet) decoding to exactly 32 bytes.
pub fn is_contract_id(s: &str) -> bool {
    let mut buf = [0u8; 32];
    matches!(bs58::decode(s).onto(&mut buf), Ok(32))
}

/// Scans one byte buffer; convenience for single-blob extractors.
pub fn scan(own_id: &str, bytes: &[u8]) -> Vec<Discovered> {
    let mut set = LinkSet::new(own_id);
    set.scan(bytes);
    set.into_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: &str = "raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv";
    const OTHER: &str = "E4m5WbaC4cdbpDjL82WfYUnrM9iMnfaaN8Tsn7UHPMjZ";

    /// Base58 of `zeros` zero bytes then `n - zeros` bytes of 7.
    fn b58(n: usize, zeros: usize) -> String {
        let mut v = vec![7u8; n];
        v[..zeros].fill(0);
        bs58::encode(v).into_string()
    }

    #[test]
    fn scanner_cases() {
        // Valid 32-byte key is a candidate; link pattern confirms it.
        let key = b58(32, 0);
        assert_eq!(scan(OWN, key.as_bytes()), vec![Discovered { id: key.clone(), candidate: true }]);
        let text = format!("x {key} y freenet://{key}/index.html");
        assert_eq!(scan(OWN, text.as_bytes()), vec![Discovered { id: key.clone(), candidate: false }]);

        // 31- and 33-byte decodes are rejected even inside link patterns.
        for (n, zeros) in [(31, 0), (33, 10)] {
            let bad = b58(n, zeros);
            assert!((32..=44).contains(&bad.len()), "test key length {}", bad.len());
            assert!(scan(OWN, format!("{bad} freenet:{bad}").as_bytes()).is_empty());
        }

        // Own id excluded; every link pattern recognised.
        let text = format!(
            "freenet:{OWN} /v1/contract/web/{OWN}/ /v2/contract/web/{OTHER}/a freenet.org/open#{OTHER}"
        );
        assert_eq!(scan(OWN, text.as_bytes()), vec![Discovered { id: OTHER.into(), candidate: false }]);

        // An id embedded in a longer token is not an id.
        assert!(scan(OWN, format!("{OTHER}xyz").as_bytes()).is_empty());

        // Candidates are capped per source.
        let many: String = (0..MAX_CANDIDATES as u32 + 10)
            .map(|i| {
                let mut k = [9u8; 32];
                k[..4].copy_from_slice(&i.to_be_bytes());
                bs58::encode(k).into_string() + " "
            })
            .collect();
        assert_eq!(scan(OWN, many.as_bytes()).len(), MAX_CANDIDATES);
    }
}

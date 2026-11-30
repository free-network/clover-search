//! Link scanner shared by extractors: finds contract ids in arbitrary bytes.
//!
//! Link patterns (`freenet:<id>`, `freenet://<id>`, `/v1/contract/web/<id>`,
//! `/v2/contract/web/<id>`, `freenet.org/open#<id>`) yield confirmed links.
//! Bare base58 strings that decode to exactly 32 bytes, and 64-char hex strings
//! (re-encoded as base58), yield candidates.
//! FreeNames links (`freenet:<name>[/sub]`, `freenet://<name>[/sub]`, `fn:<name>[/sub]`)
//! are collected as found, one per `(name, sub)`, for the crawler to resolve.
//! Code-host URLs (GitHub, GitLab, Codeberg) are collected as repo roots.
//!
//! [`scan`] takes any bytes: HTML, JS, JSON, raw state, or a contract's wasm code
//! (string literals sit verbatim in a wasm module's data section).

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::bytes::{Captures, Regex};

use super::{Discovered, Extracted, freenames};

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

/// A FreeNames link candidate; validated by [`freenames::parse_name_link`].
static NAME_LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:freenet:(?://)?|fn:)[a-z0-9._~/?#@!$&*+;=%-]+").unwrap());

/// `host[/:]owner/repo`; `:` only in the scp-like `git@host:owner/repo` form.
static CODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:www\.)?(github\.com|gitlab\.com|codeberg\.org)([/:])([a-z0-9][a-z0-9_.-]*)/([a-z0-9][a-z0-9_.-]*)")
        .unwrap()
});

/// First path segments on code hosts that are site pages, not owners.
const NON_REPO_OWNERS: &[&str] = &[
    "about", "apps", "collections", "contact", "customer-stories", "dashboard", "enterprise", "explore",
    "features", "help", "issues", "join", "login", "logout", "marketplace", "new", "notifications", "orgs",
    "pricing", "pulls", "search", "security", "settings", "signup", "site", "sponsors", "topics", "trending",
    "user", "users",
];

/// Deduplicated ids found in one source contract.
pub struct LinkSet {
    own_id: String,
    index: HashMap<String, usize>,
    found: Vec<Discovered>,
    candidates: usize,
    code_links: Vec<String>,
    code_seen: HashSet<String>,
    name_links: Vec<String>,
    name_seen: HashSet<(String, String)>,
}

impl LinkSet {
    /// `own_id` is the contract being extracted; it is never reported.
    pub fn new(own_id: &str) -> Self {
        Self {
            own_id: own_id.to_owned(),
            index: HashMap::new(),
            found: Vec::new(),
            candidates: 0,
            code_links: Vec::new(),
            code_seen: HashSet::new(),
            name_links: Vec::new(),
            name_seen: HashSet::new(),
        }
    }

    /// Scans `bytes` for link patterns, bare base58 and hex ids, FreeNames links
    /// and code-host URLs.
    pub fn scan(&mut self, bytes: &[u8]) {
        for cap in LINK.captures_iter(bytes) {
            let m = cap.get(1).unwrap();
            // The id must end at a token boundary, not inside a longer word.
            if bytes.get(m.end()).is_some_and(u8::is_ascii_alphanumeric) {
                continue;
            }
            self.add(ascii(m.as_bytes()), false);
        }
        for m in WORD.find_iter(bytes) {
            let word = ascii(m.as_bytes());
            if (32..=44).contains(&word.len()) {
                self.add(word, true);
            } else if word.len() == 64
                && let Ok(key) = hex::decode(word)
            {
                self.add(&bs58::encode(key).into_string(), true);
            }
        }
        for m in NAME_LINK.find_iter(bytes) {
            // Only at a token start, so `{fn:i,` in minified JS is not a name link.
            let prev = m.start().checked_sub(1).map(|i| bytes[i]);
            if prev.is_some_and(|b| !(b.is_ascii_whitespace() || b"\"'`(<>[=".contains(&b))) {
                continue;
            }
            let raw = ascii(m.as_bytes()).trim_end_matches(['.', ',', ';', '!', '?']);
            if let Some(key) = freenames::parse_name_link(raw)
                && self.name_seen.insert(key)
            {
                self.name_links.push(raw.to_owned());
            }
        }
        for cap in CODE.captures_iter(bytes) {
            if let Some(url) = code_repo(bytes, &cap) {
                self.add_code_link(url);
            }
        }
    }

    /// Adds a 32-byte binary value (e.g. from decoded JSON or CBOR) as a candidate id.
    pub fn add_candidate_key(&mut self, key: &[u8; 32]) {
        self.add(&bs58::encode(key).into_string(), true);
    }

    /// Adds an already normalized repo URL (see [`normalize_code_url`]).
    pub fn add_code_link(&mut self, url: String) {
        if self.code_seen.insert(url.clone()) {
            self.code_links.push(url);
        }
    }

    /// Everything found, with no docs, aliases or app code.
    pub fn into_extracted(self) -> Extracted {
        Extracted {
            discovered: self.found,
            code_links: self.code_links,
            name_links: self.name_links,
            ..Default::default()
        }
    }

    fn add(&mut self, id: &str, candidate: bool) {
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

/// The scanner regexes only match ASCII.
fn ascii(b: &[u8]) -> &str {
    std::str::from_utf8(b).unwrap()
}

/// True if `s` is base58 (Bitcoin alphabet) decoding to exactly 32 bytes.
pub fn is_contract_id(s: &str) -> bool {
    let mut buf = [0u8; 32];
    matches!(bs58::decode(s).onto(&mut buf), Ok(32))
}

/// Scans one byte buffer; convenience for single-blob extractors.
pub fn scan(own_id: &str, bytes: &[u8]) -> Extracted {
    let mut set = LinkSet::new(own_id);
    set.scan(bytes);
    set.into_extracted()
}

/// Normalizes a code-host URL to `https://<host>/<owner>/<repo>`, all lowercase.
/// Also takes npm `repository` shorthands: `owner/repo`, `github:owner/repo`, `gitlab:owner/repo`.
pub fn normalize_code_url(s: &str) -> Option<String> {
    let s = s.trim();
    let expanded = match s.split_once(':') {
        Some(("github", rest)) => format!("github.com/{rest}"),
        Some(("gitlab", rest)) => format!("gitlab.com/{rest}"),
        None if s.matches('/').count() == 1 => format!("github.com/{s}"),
        _ => s.to_owned(),
    };
    let hay = expanded.as_bytes();
    CODE.captures_iter(hay).find_map(|cap| code_repo(hay, &cap))
}

fn code_repo(hay: &[u8], cap: &Captures) -> Option<String> {
    let start = cap.get(0).unwrap().start();
    let prev = start.checked_sub(1).map(|i| hay[i]);
    // Not part of a longer host name (gist.github.com, notgithub.com).
    if prev.is_some_and(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b)) {
        return None;
    }
    if &cap[2] == b":" && prev != Some(b'@') {
        return None;
    }
    // All groups are ASCII.
    let lower = |i| std::str::from_utf8(&cap[i]).unwrap().to_ascii_lowercase();
    let (host, owner, repo) = (lower(1), lower(3), lower(4));
    if NON_REPO_OWNERS.contains(&owner.as_str()) {
        return None;
    }
    let repo = repo.trim_end_matches('.');
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    (!repo.is_empty()).then(|| format!("https://{host}/{owner}/{repo}"))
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
        assert_eq!(scan(OWN, key.as_bytes()).discovered, vec![Discovered { id: key.clone(), candidate: true }]);
        let text = format!("x {key} y freenet://{key}/index.html");
        assert_eq!(scan(OWN, text.as_bytes()).discovered, vec![Discovered { id: key.clone(), candidate: false }]);

        // 31- and 33-byte decodes are rejected even inside link patterns.
        for (n, zeros) in [(31, 0), (33, 10)] {
            let bad = b58(n, zeros);
            assert!((32..=44).contains(&bad.len()), "test key length {}", bad.len());
            assert!(scan(OWN, format!("{bad} freenet:{bad}").as_bytes()).discovered.is_empty());
        }

        // Own id excluded; every link pattern recognised.
        let text = format!(
            "freenet:{OWN} /v1/contract/web/{OWN}/ /v2/contract/web/{OTHER}/a freenet.org/open#{OTHER}"
        );
        assert_eq!(scan(OWN, text.as_bytes()).discovered, vec![Discovered { id: OTHER.into(), candidate: false }]);

        // An id embedded in a longer token is not an id.
        assert!(scan(OWN, format!("{OTHER}xyz").as_bytes()).discovered.is_empty());

        // Candidates are capped per source.
        let many: String = (0..MAX_CANDIDATES as u32 + 10)
            .map(|i| {
                let mut k = [9u8; 32];
                k[..4].copy_from_slice(&i.to_be_bytes());
                bs58::encode(k).into_string() + " "
            })
            .collect();
        assert_eq!(scan(OWN, many.as_bytes()).discovered.len(), MAX_CANDIDATES);
    }

    #[test]
    fn hex_candidates() {
        let key = [0xabu8; 32];
        let want = vec![Discovered { id: bs58::encode(key).into_string(), candidate: true }];
        let lower = hex::encode(key);
        let upper = lower.to_ascii_uppercase();
        assert_eq!(scan(OWN, format!("key={lower};").as_bytes()).discovered, want);
        assert_eq!(scan(OWN, format!("{lower} {upper}").as_bytes()).discovered, want);
        // Not token-bounded, or not 64 chars: ignored.
        for bad in [format!("{lower}a"), format!("x{lower}"), lower[..62].to_owned()] {
            assert!(scan(OWN, bad.as_bytes()).discovered.is_empty(), "{bad}");
        }
        // Own id in hex is excluded; hex candidates share the cap with base58 ones.
        let own = hex::encode(bs58::decode(OWN).into_vec().unwrap());
        assert!(scan(OWN, own.as_bytes()).discovered.is_empty());
        let many: String = (0..MAX_CANDIDATES as u32 + 10)
            .map(|i| {
                let mut k = [9u8; 32];
                k[..4].copy_from_slice(&i.to_be_bytes());
                hex::encode(k) + " "
            })
            .collect();
        assert_eq!(scan(OWN, many.as_bytes()).discovered.len(), MAX_CANDIDATES);
    }

    #[test]
    fn name_links() {
        let text = format!(
            r#"<a href="freenet:scobru/freetunes">tunes</a> see fn:scobru. or FN:Bob,
            freenet://alice/blog/post-1?x=1 freenet://alice/blog/post-2 (fn:carol/@)
            freenet:{OTHER} fn:{OTHER} minified {{fn:i,freenet:e}} defn:x fn:-bad fn:ok/Bad_sub"#
        );
        let out = scan(OWN, text.as_bytes());
        assert_eq!(
            out.name_links,
            ["freenet:scobru/freetunes", "fn:scobru", "freenet://alice/blog/post-1?x=1", "fn:carol/@"]
        );
        assert_eq!(out.discovered, vec![Discovered { id: OTHER.into(), candidate: false }]);
    }

    #[test]
    fn code_links() {
        let text = br#"
            <a href="https://GitHub.com/Scobru/FreeNames/tree/main/docs?x=1#readme">src</a>
            git clone https://github.com/scobru/freenames.git.
            git@github.com:freenet/river.git
            https://www.gitlab.com/group/project/-/issues/3
            codeberg.org/someone/thing/src/branch/main
            https://github.com/features/actions https://github.com/orgs/freenet/people
            https://gist.github.com/someone/abc123 notgithub.com/a/b https://github.com/freenet
            see github.com: nothing, localhost:github.com:8080/x
        "#;
        assert_eq!(
            scan(OWN, text).code_links,
            [
                "https://github.com/scobru/freenames",
                "https://github.com/freenet/river",
                "https://gitlab.com/group/project",
                "https://codeberg.org/someone/thing",
            ]
        );
        for (input, want) in [
            ("git+https://github.com/freenet/freenet-core.git", Some("https://github.com/freenet/freenet-core")),
            ("git@github.com:freenet/river.git", Some("https://github.com/freenet/river")),
            ("github:Scobru/freenames", Some("https://github.com/scobru/freenames")),
            ("gitlab:group/proj", Some("https://gitlab.com/group/proj")),
            ("freenet/river", Some("https://github.com/freenet/river")),
            ("https://bitbucket.org/a/b", None),
        ] {
            assert_eq!(normalize_code_url(input).as_deref(), want, "{input}");
        }
    }
}

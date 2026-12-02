//! Turning index data into things a browser can open, and the
//! `#q=…&p=…&idx=…` URL hash.

/// Where a result's link goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A path on the node's own origin, `/v1/contract/web/<id>/…`. Opened with
    /// `target=_blank`: a new tab escapes the app's sandboxed iframe and the
    /// node wraps the target contract in its own shell (freenet-core
    /// `server/path_handlers.rs`).
    Node(String),
    /// An `https://` URL outside Freenet (e.g. a River invite on freenet.org).
    External(String),
}

impl Target {
    pub fn href(&self) -> &str {
        match self {
            Self::Node(s) | Self::External(s) => s,
        }
    }
}

/// Resolve a doc link from the index (DESIGN §5 "Links").
///
/// * `freenet:<id>[/path]` and `freenet://<id>[/path]` → `/v1/contract/web/<id>/path`
/// * `/v1/contract/web/<id>/…` stays as it is
/// * `https://freenet.org/open#<id>[/path]` (Freenet's share links, e.g. River rooms)
///   → `/v1/contract/web/<id>/path`, opened on the local node
/// * any other `https://…` stays as it is
///
/// `<id>` must be a base58 contract id (32 bytes). Anything else is an error,
/// shown with the result rather than guessed at.
pub fn resolve(link: &str) -> Result<Target, String> {
    if let Some(rest) = link.strip_prefix("freenet:") {
        let rest = rest.strip_prefix("//").unwrap_or(rest);
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (id, tail) = rest.split_at(end);
        check_id(id).map_err(|e| format!("{link}: {e}"))?;
        let tail = tail.strip_prefix('/').unwrap_or(tail);
        return Ok(Target::Node(format!("/v1/contract/web/{id}/{tail}")));
    }
    if let Some(rest) = link.strip_prefix("/v1/contract/web/") {
        let id = &rest[..rest.find('/').unwrap_or(rest.len())];
        check_id(id).map_err(|e| format!("{link}: {e}"))?;
        return Ok(Target::Node(link.to_owned()));
    }
    if let Some(rest) = ["https://freenet.org/open#", "https://freenet.org/open/#"]
        .iter()
        .find_map(|p| link.strip_prefix(p))
    {
        return resolve(&format!("freenet:{rest}"));
    }
    if link.starts_with("https://") && !link.contains(char::is_whitespace) {
        return Ok(Target::External(link.to_owned()));
    }
    Err(format!("unsupported link {link:?}"))
}

fn check_id(id: &str) -> Result<(), String> {
    match bs58::decode(id).into_vec() {
        Ok(b) if b.len() == 32 => Ok(()),
        Ok(b) => Err(format!("contract id decodes to {} bytes, not 32", b.len())),
        Err(e) => Err(format!("contract id is not base58: {e}")),
    }
}

/// The source badge: `(href, label)` for a repo given as a URL or as
/// `host/owner/repo`. `None` if it isn't a plain `host/path`.
pub fn source(repo: &str) -> Option<(String, String)> {
    let bare = repo
        .strip_prefix("https://")
        .or_else(|| repo.strip_prefix("http://"))
        .unwrap_or(repo)
        .trim_end_matches('/');
    let (host, path) = bare.split_once('/')?;
    let host_ok = host.contains('.')
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
    let path_ok = !path.is_empty()
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./~".contains(c));
    (host_ok && path_ok).then(|| (format!("https://{bare}"), path.to_owned()))
}

/// The URL hash for a query: `#q=<percent-encoded>`.
pub fn query_hash(q: &str) -> String {
    format!("#q={}", encode(q))
}

/// The URL hash for a query, its results page (1-based), whether the unfinished
/// last word expands to all its completions ("Show all words starting with …")
/// and the trust list's `idx=` value (DESIGN §6 "Several indexes"):
/// `#q=…&p=…&all=1&idx=…`, leaving out an empty part, page 1 and `all` off (and
/// the page and `all` when there is no query), `#` if all are.
pub fn state_hash(q: &str, page: usize, all: bool, idx: Option<&str>) -> String {
    let mut hash = if q.is_empty() {
        "#".to_owned()
    } else {
        query_hash(q)
    };
    if !q.is_empty() && page > 1 {
        hash += &format!("&p={page}");
    }
    if !q.is_empty() && all {
        hash += "&all=1";
    }
    if let Some(idx) = idx {
        hash += if q.is_empty() { "idx=" } else { "&idx=" };
        hash += idx;
    }
    hash
}

/// The URL hash of the reader (DESIGN §6 "Reader") for `r`, over the search for
/// `q` (kept, so its words are highlighted and Back returns to its results):
/// `#q=…&read=<contract>~<kind>~<item>&idx=…`, the item percent-encoded.
pub fn read_hash(q: &str, r: &clover_index::ReadRef, idx: Option<&str>) -> String {
    let mut hash = state_hash(q, 1, false, None);
    hash += if hash == "#" { "read=" } else { "&read=" };
    hash += &format!(
        "{}~{}~{}",
        encode(&r.contract),
        encode(&r.kind),
        encode(&r.item)
    );
    if let Some(idx) = idx {
        hash += "&idx=";
        hash += idx;
    }
    hash
}

/// The doc the reader shows, from a hash written by [`read_hash`].
pub fn hash_read(hash: &str) -> Option<clover_index::ReadRef> {
    let mut parts = hash_param(hash, "read")?.splitn(3, '~');
    let (contract, kind, item) = (parts.next()?, parts.next()?, parts.next()?);
    (!contract.is_empty() && !kind.is_empty()).then(|| clover_index::ReadRef {
        contract: decode(contract),
        kind: decode(kind),
        item: decode(item),
    })
}

/// The URL hash of the search tips page: `#help`, with the trust list's
/// `idx=` kept (`#help&idx=…`).
pub fn help_hash(idx: Option<&str>) -> String {
    match idx {
        Some(idx) => format!("#help&idx={idx}"),
        None => "#help".to_owned(),
    }
}

/// The hash asks for the search tips page.
pub fn is_help(hash: &str) -> bool {
    let hash = hash.strip_prefix('#').unwrap_or(hash);
    hash.split('&').any(|kv| kv == "help")
}

/// The URL hash of the top sites page: `#top`, with the trust list's `idx=`
/// kept (`#top&idx=…`).
pub fn top_hash(idx: Option<&str>) -> String {
    match idx {
        Some(idx) => format!("#top&idx={idx}"),
        None => "#top".to_owned(),
    }
}

/// The hash asks for the top sites page.
pub fn is_top(hash: &str) -> bool {
    let hash = hash.strip_prefix('#').unwrap_or(hash);
    hash.split('&').any(|kv| kv == "top")
}

/// The URL hash of the link graph page centred on contract `id` (`#graph=<id>`, or
/// `#graph` for its start), with the trust list's `idx=` kept.
pub fn graph_hash(id: &str, idx: Option<&str>) -> String {
    let mut hash = if id.is_empty() {
        "#graph".to_owned()
    } else {
        format!("#graph={}", encode(id))
    };
    if let Some(idx) = idx {
        hash += "&idx=";
        hash += idx;
    }
    hash
}

/// The contract the hash centres the link graph page on: `Some("")` for its start,
/// `None` if it does not ask for the page.
pub fn hash_graph(hash: &str) -> Option<String> {
    let bare = hash.strip_prefix('#').unwrap_or(hash);
    if bare.split('&').any(|kv| kv == "graph") {
        return Some(String::new());
    }
    hash_param(hash, "graph").map(decode)
}

/// The query in a URL hash written by [`query_hash`] (or by hand: `+` is a
/// space). `None` if there is no `q=`.
pub fn hash_query(hash: &str) -> Option<String> {
    hash_param(hash, "q").map(decode)
}

/// The results page in a URL hash (`p=`, 1-based): 1 if there is none or it
/// isn't a positive number.
pub fn hash_page(hash: &str) -> usize {
    hash_param(hash, "p")
        .and_then(|p| p.parse::<usize>().ok())
        .filter(|&p| p > 0)
        .unwrap_or(1)
}

/// Whether a URL hash asks for every completion of the unfinished last word
/// (`all=1`).
pub fn hash_all(hash: &str) -> bool {
    hash_param(hash, "all") == Some("1")
}

/// Whether a URL hash asks to show NSFW results (`nsfw=1`, DESIGN §6 "NSFW").
pub fn hash_nsfw(hash: &str) -> bool {
    hash_param(hash, "nsfw") == Some("1")
}

/// `hash` with `nsfw=1` added when `on`: the setting is kept in every hash the page
/// writes, like the trust list.
pub fn with_nsfw(hash: &str, on: bool) -> String {
    match (on, hash) {
        (false, _) => hash.to_owned(),
        (true, "#") => "#nsfw=1".to_owned(),
        (true, _) => format!("{hash}&nsfw=1"),
    }
}

/// The query an index is asked: `-type:nsfw` in front unless NSFW results are shown or
/// the query asks for `type:nsfw` itself. In front, so an unfinished last word stays a
/// prefix.
pub fn search_query(q: &str, show_nsfw: bool) -> String {
    let parsed = clover_index::parse_query(q);
    if show_nsfw
        || parsed
            .include
            .iter()
            .chain(&parsed.exclude)
            .any(|t| t == clover_index::NSFW)
    {
        q.to_owned()
    } else {
        format!("-type:{} {q}", clover_index::NSFW)
    }
}

/// The raw (still encoded) value of `key=` in a URL hash.
pub fn hash_param<'a>(hash: &'a str, key: &str) -> Option<&'a str> {
    let hash = hash.strip_prefix('#').unwrap_or(hash);
    hash.split('&')
        .find_map(|kv| kv.strip_prefix(key)?.strip_prefix('='))
}

/// Percent-encode all but ASCII letters, digits and `-_.~`.
pub fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out += &format!("%{b:02X}");
        }
    }
    out
}

/// Undo [`encode`]; `+` is a space, a stray `%` stays as it is.
pub fn decode(value: &str) -> String {
    let mut bytes = Vec::with_capacity(value.len());
    let mut it = value.bytes();
    while let Some(b) = it.next() {
        match b {
            b'+' => bytes.push(b' '),
            b'%' => {
                let hex = [it.next(), it.next()];
                match hex {
                    [Some(h), Some(l)] if h.is_ascii_hexdigit() && l.is_ascii_hexdigit() => {
                        let s = [h, l];
                        bytes
                            .push(u8::from_str_radix(std::str::from_utf8(&s).unwrap(), 16).unwrap())
                    }
                    _ => {
                        bytes.push(b'%');
                        bytes.extend(hex.into_iter().flatten());
                    }
                }
            }
            _ => bytes.push(b),
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// "3 min ago" for a timestamp `ts` (ms) seen at `now` (ms).
pub fn relative_time(ts: u64, now: u64) -> String {
    const MIN: u64 = 60_000;
    const HOUR: u64 = 60 * MIN;
    const DAY: u64 = 24 * HOUR;
    let Some(age) = now.checked_sub(ts) else {
        return "just now".into();
    };
    match age {
        a if a < MIN => "just now".into(),
        a if a < HOUR => format!("{} min ago", a / MIN),
        a if a < DAY => format!("{} h ago", a / HOUR),
        a if a < 30 * DAY => format!("{} d ago", a / DAY),
        a if a < 365 * DAY => format!("{} mo ago", a / (30 * DAY)),
        a => format!("{} y ago", a / (365 * DAY)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "E4m5WbaC4cdbpDjL82WfYUnrM9iMnfaaN8Tsn7UHPMjZ";

    #[test]
    fn reader_hash() {
        let r = clover_index::ReadRef {
            contract: "Ex88TLL48HQPA6CuYQuhc2zKFjcEdUeHbreNBrfVL2Sw".into(),
            kind: "radica-feed".into(),
            item: "comment/p~1/a&b c".into(),
        };
        let h = read_hash("cats & dogs", &r, Some("X:l"));
        assert!(h.starts_with("#q=cats%20%26%20dogs&read=Ex88"), "{h}");
        assert_eq!(hash_read(&h), Some(r.clone()));
        assert_eq!(hash_query(&h).as_deref(), Some("cats & dogs"));
        assert_eq!(hash_param(&h, "idx"), Some("X:l"));
        let bare = read_hash("", &r, None);
        assert!(bare.starts_with("#read="), "{bare}");
        assert_eq!(hash_read(&bare), Some(r));
        assert_eq!(hash_read("#q=a"), None);
        assert_eq!(hash_read("#read=~x~y"), None);
    }

    #[test]
    fn freenet_links_go_through_the_node() {
        let node = |s: &str| Ok(Target::Node(s.to_owned()));
        assert_eq!(
            resolve(&format!("freenet:{ID}/news/index.html")),
            node(&format!("/v1/contract/web/{ID}/news/index.html"))
        );
        assert_eq!(
            resolve(&format!("freenet:{ID}")),
            node(&format!("/v1/contract/web/{ID}/"))
        );
        assert_eq!(
            resolve(&format!("freenet:{ID}/")),
            node(&format!("/v1/contract/web/{ID}/"))
        );
        assert_eq!(
            resolve(&format!("freenet://{ID}/a.html?x=1#top")),
            node(&format!("/v1/contract/web/{ID}/a.html?x=1#top"))
        );
        assert_eq!(
            resolve(&format!("freenet:{ID}?room=abc")),
            node(&format!("/v1/contract/web/{ID}/?room=abc"))
        );
        let path = format!("/v1/contract/web/{ID}/?room=abc");
        assert_eq!(resolve(&path), node(&path));
        // Freenet share links open on the local node (River room links look like this).
        assert_eq!(
            resolve(&format!("https://freenet.org/open#{ID}/?room=abc")),
            node(&format!("/v1/contract/web/{ID}/?room=abc"))
        );
        assert_eq!(
            resolve(&format!("https://freenet.org/open/#{ID}")),
            node(&format!("/v1/contract/web/{ID}/"))
        );
        assert!(
            resolve("https://freenet.org/open#x").is_err(),
            "not a contract id"
        );
        assert_eq!(
            resolve("https://freenet.org/faq"),
            Ok(Target::External("https://freenet.org/faq".into()))
        );
    }

    #[test]
    fn bad_links_are_errors() {
        assert!(
            resolve("freenet:alice/blog").is_err(),
            "a FreeNames name is not an id"
        );
        assert!(resolve("freenet:0OIl/x").is_err(), "not base58");
        assert!(resolve("/v1/contract/web/abc/").is_err());
        assert!(resolve("javascript:alert(1)").is_err());
        assert!(resolve("http://example.com").is_err());
        assert!(resolve("").is_err());
    }

    #[test]
    fn source_badge() {
        assert_eq!(
            source("https://github.com/freenet/river"),
            Some((
                "https://github.com/freenet/river".into(),
                "freenet/river".into()
            ))
        );
        assert_eq!(
            source("gitlab.com/group/sub/repo/"),
            Some((
                "https://gitlab.com/group/sub/repo".into(),
                "group/sub/repo".into()
            ))
        );
        assert_eq!(source("javascript:alert(1)//x"), None);
        assert_eq!(source("github.com"), None);
        assert_eq!(source("github.com/a b"), None);
    }

    #[test]
    fn query_hash_roundtrip() {
        for q in ["freenet", "hello world", "a&b=c#d%e+f", "zürich 自由", ""] {
            let h = query_hash(q);
            assert!(
                h[3..]
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.~%".contains(&b))
            );
            assert_eq!(hash_query(&h).as_deref(), Some(q));
        }
        assert_eq!(hash_query("#q=hello+world").as_deref(), Some("hello world"));
        assert_eq!(hash_query("#x=1&q=a").as_deref(), Some("a"));
        assert_eq!(hash_query("#q=100%").as_deref(), Some("100%"));
        assert_eq!(hash_query("#river-processed=1"), None);
        assert_eq!(hash_query(""), None);
        assert_eq!(hash_query("#qq=a"), None);
    }

    #[test]
    fn nsfw_setting() {
        assert_eq!(with_nsfw("#", true), "#nsfw=1");
        assert_eq!(with_nsfw("#q=a", true), "#q=a&nsfw=1");
        assert_eq!(with_nsfw("#q=a", false), "#q=a");
        assert!(hash_nsfw(&with_nsfw("#help&idx=X", true)));
        assert!(!hash_nsfw("#q=a"));
        assert_eq!(search_query("freen", false), "-type:nsfw freen");
        assert_eq!(
            clover_index::query_prefix(
                &clover_index::parse_query(&search_query("freen", false)).text
            )
            .as_deref(),
            Some("freen")
        );
        assert_eq!(search_query("freen", true), "freen");
        assert_eq!(search_query("x type:nsfw", false), "x type:nsfw");
        assert_eq!(search_query("x -type:NSFW", false), "x -type:NSFW");
    }

    #[test]
    fn state_hash_parts() {
        assert_eq!(state_hash("", 1, false, None), "#");
        assert_eq!(state_hash("a b", 1, false, None), "#q=a%20b");
        assert_eq!(state_hash("", 1, false, Some("X,Y")), "#idx=X,Y");
        let h = state_hash("a&b", 1, false, Some("X:l%2C"));
        assert_eq!(h, "#q=a%26b&idx=X:l%2C");
        assert_eq!(hash_query(&h).as_deref(), Some("a&b"));
        assert_eq!(hash_param(&h, "idx"), Some("X:l%2C"));
        assert_eq!(hash_param("#q=1", "idx"), None);
    }

    /// The page goes into the hash with the query and the trust list, and
    /// comes back out; page 1 (a new query) is the hash without `p=`.
    #[test]
    fn page_in_the_hash() {
        let h = state_hash("p=2 & more", 3, false, Some("X:l"));
        assert_eq!(h, "#q=p%3D2%20%26%20more&p=3&idx=X:l");
        assert_eq!(hash_page(&h), 3);
        assert_eq!(hash_query(&h).as_deref(), Some("p=2 & more"));
        assert_eq!(hash_param(&h, "idx"), Some("X:l"));
        // A new query starts on page 1: no `p=`, read back as 1.
        let fresh = state_hash("other", 1, false, Some("X:l"));
        assert!(!fresh.contains("&p="));
        assert_eq!(hash_page(&fresh), 1);
        // No query, no page.
        assert_eq!(state_hash("", 4, false, None), "#");
        // "Show all words" survives reloads and shared links; a page 1 search drops it.
        let h = state_hash("freen", 2, true, Some("X"));
        assert_eq!(h, "#q=freen&p=2&all=1&idx=X");
        assert!(hash_all(&h));
        assert!(!hash_all(&state_hash("freen", 1, false, None)));
        assert_eq!(state_hash("", 1, true, None), "#");
        for bad in ["#q=a&p=0", "#q=a&p=-1", "#q=a&p=x", "#q=a&p=", "#q=a"] {
            assert_eq!(hash_page(bad), 1, "{bad}");
        }
        assert_eq!(hash_page("#p=12&q=a"), 12);
    }

    #[test]
    fn help_route() {
        assert_eq!(help_hash(None), "#help");
        let h = help_hash(Some("X:l"));
        assert_eq!(h, "#help&idx=X:l");
        assert!(is_help(&h) && is_help("#help") && is_help("help"));
        assert_eq!(hash_param(&h, "idx"), Some("X:l"), "the trust list is kept");
        assert_eq!(hash_query(&h), None);
        assert!(!is_help("#q=help") && !is_help("#") && !is_help("#helpme"));
    }

    #[test]
    fn top_route() {
        assert_eq!(top_hash(None), "#top");
        let h = top_hash(Some("X:l"));
        assert_eq!(h, "#top&idx=X:l");
        assert!(is_top(&h) && is_top("#top") && is_top("top"));
        assert_eq!(hash_param(&h, "idx"), Some("X:l"), "the trust list is kept");
        assert_eq!(hash_query(&h), None);
        assert!(!is_help(&h), "the tips page is another route");
        assert!(!is_top("#q=top") && !is_top("#") && !is_top("#topsites") && !is_top("#help"));
    }

    #[test]
    fn relative_times() {
        let now = 1_790_000_000_000;
        assert_eq!(relative_time(now + 5_000, now), "just now");
        assert_eq!(relative_time(now - 59_000, now), "just now");
        assert_eq!(relative_time(now - 3 * 60_000, now), "3 min ago");
        assert_eq!(relative_time(now - 5 * 3_600_000, now), "5 h ago");
        assert_eq!(relative_time(now - 2 * 86_400_000, now), "2 d ago");
        assert_eq!(relative_time(now - 70 * 86_400_000, now), "2 mo ago");
        assert_eq!(relative_time(now - 800 * 86_400_000, now), "2 y ago");
    }

    #[test]
    fn graph_hashes() {
        assert_eq!(graph_hash("", None), "#graph");
        assert_eq!(graph_hash("AbC", Some("x")), "#graph=AbC&idx=x");
        assert_eq!(hash_graph("#graph=AbC&idx=x").as_deref(), Some("AbC"));
        assert_eq!(hash_graph("#graph&idx=x").as_deref(), Some(""));
        assert_eq!(hash_graph("#q=graph"), None);
    }
}

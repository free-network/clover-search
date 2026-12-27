//! Radica (<https://github.com/scobru/radica>, MIT): social network on Freenet.
//!
//! Two contract kinds, both JSON (`contract/src/lib.rs`, `log-contract/src/lib.rs`):
//! - one **feed** per persona, parameters = owner Ed25519 key (32 bytes) ‖ the app path:
//!   profile, posts with their comments, the persona's follows;
//! - named **logs** of signed entries, parameters `radica/<name>|<app path>`. The
//!   `directory` log, where every persona says hello, is the main source of personas;
//!   every other log (inboxes, chats, communities) only gives its entries' authors.
//!
//! Only the current generation of each contract (`ui/src/legacy.ts` `CURRENT`, Radica
//! commit `da64dcc`) is crawled (user decision 2026-12-01): Radica's UI carries a persona's
//! older feed forward to the current key when someone opens it.
//!
//! A repost is an ordinary post whose caption carries the shared post's permalink
//! (`ui/src/repost.ts`): its doc names that post in `repost_of`, and its text is the rest.
//!
//! Signatures are not checked here: a feed is only read if its id is the feed id of the
//! owner its state names, so the node validated it with Radica's contract, which checks
//! every record.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use anyhow::{Context, bail};
use freenet_stdlib::prelude::{ContractKey, Parameters};
use serde::Deserialize;
use std::collections::BTreeMap;

use super::links::LinkSet;
use super::{AuthorName, Discovered, Doc, DocKind, Extracted};

/// The Radica web app; profiles and posts link into it.
pub const WEBAPP_ID: &str = "Ex88TLL48HQPA6CuYQuhc2zKFjcEdUeHbreNBrfVL2Sw";

/// Radica's heavy files (its stock GIFs) live in a web container of their own
/// (`ui/freenet-assets.json` `key`, `ui/src/heavyAssets.ts`).
pub const ASSETS_ID: &str = "2WZYMmNt4TfwVG9y7hsMSTenLgTdwYpQKDXg3fT7KC3t";

/// The app path every feed and log of the published Radica is bound to
/// (`ui/src/whoiam.ts` `RADICA_APP_PATH`). Another build (a testnet's) binds
/// its own: the `*_in` functions take it, and [`app_path_of_log`] reads it
/// from a log's parameters.
pub const APP_PATH: &str = "/v1/contract/web/Ex88TLL48HQPA6CuYQuhc2zKFjcEdUeHbreNBrfVL2Sw/";

/// The app path a Radica log's parameters (`radica/<name>|<app path>`) name.
pub fn app_path_of_log(params: &[u8]) -> Option<&str> {
    let s = std::str::from_utf8(params).ok()?;
    let (name, path) = s.strip_prefix("radica/")?.split_once('|')?;
    let id = path.strip_prefix("/v1/contract/web/")?.strip_suffix('/')?;
    (!name.is_empty() && !id.is_empty() && !id.contains('/')).then_some(path)
}

/// `CURRENT.feed` and `CURRENT.log` in `ui/src/legacy.ts` (hex BLAKE3 of the wasm).
/// A new build moves every feed and log to a new key; Radica's UI carries a
/// persona's feed forward only when they next open it.
const FEED_CODE_HASH: &str = "b3a184f386cdb88fcb2ff2b021c807652a6c1ddaf05e72db34470d725b3ab121"; // v5 (TASK-148)
const LOG_CODE_HASH: &str = "84efb902b685e88766d01113c6d734bf33a619a925ecc203f418f2dfd7218e23"; // v4 (TASK-148)
/// `LEGACY.feed[0]` (v4): where a persona who has not opened Radica since keeps their posts.
const PREVIOUS_FEED_CODE_HASH: &str =
    "1de9075bc1c26691d00dccfc15bccb11a8a6aea13424d2eab1de835b6a581bce";
/// Feed v3: stable item-key prefix used by fedlink so bridged Mastodon posts survive re-keys.
const ITEM_KEY_FEED_CODE_HASH: &str =
    "e2809fdacbeeccd70a43a9651d6d59b8591a2d35ca0581ef709dd02f17a53367";
/// `CURRENT.media`: one post image, content-addressed (params = BLAKE3 of the bytes).
const MEDIA_CODE_HASH: &str = "393faa96c8109d08700643c3bc419266dce25a0f380db6e16ce4ee6a125d0762";

/// A post's image reference (`ui/src/media.ts` `MEDIA_PREFIX`): `radica-media:<hash hex>`.
const MEDIA_PREFIX: &str = "radica-media:";

/// An article post's caption ends with this marker and the body's media hash
/// (`ui/src/articles.ts` `ARTICLE_PREFIX`).
const ARTICLE_PREFIX: &str = "radica-article:";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RadicaKind {
    Feed,
    Log,
    /// A post image: no doc of its own (its post previews it).
    Media,
}

fn b58_of_hex(h: &str) -> String {
    bs58::encode(hex::decode(h).expect("code hash constant is hex")).into_string()
}

static FEED_B58: LazyLock<String> = LazyLock::new(|| b58_of_hex(FEED_CODE_HASH));
static PREVIOUS_FEED_B58: LazyLock<String> = LazyLock::new(|| b58_of_hex(PREVIOUS_FEED_CODE_HASH));
static ITEM_KEY_FEED_B58: LazyLock<String> = LazyLock::new(|| b58_of_hex(ITEM_KEY_FEED_CODE_HASH));
static LOG_B58: LazyLock<String> = LazyLock::new(|| b58_of_hex(LOG_CODE_HASH));
static MEDIA_B58: LazyLock<String> = LazyLock::new(|| b58_of_hex(MEDIA_CODE_HASH));

/// Base58 code hash of every Radica contract kind we read.
pub fn code_hashes() -> [(RadicaKind, String); 3] {
    [
        (RadicaKind::Feed, FEED_B58.clone()),
        (RadicaKind::Log, LOG_B58.clone()),
        (RadicaKind::Media, MEDIA_B58.clone()),
    ]
}

/// The Radica contract kind with this base58 code hash, if any.
pub fn kind_of(code_hash: &str) -> Option<RadicaKind> {
    code_hashes()
        .into_iter()
        .find(|(_, h)| h == code_hash)
        .map(|(k, _)| k)
}

fn instance_id(code_b58: &str, params: Vec<u8>) -> String {
    ContractKey::from_params(code_b58, Parameters::from(params))
        .expect("code hash constant is valid")
        .encoded_contract_id()
}

/// The feed id of the persona with this hex public key, `None` if it is not 32 bytes of hex.
pub fn feed_id(pubkey_hex: &str) -> Option<String> {
    feed_id_in(APP_PATH, pubkey_hex)
}

/// [`feed_id`] in the Radica served at `app_path`.
pub fn feed_id_in(app_path: &str, pubkey_hex: &str) -> Option<String> {
    feed_id_under(&FEED_B58, app_path, pubkey_hex)
}

/// The persona's feed under the previous feed contract build (see [`feed_id`]).
pub fn previous_feed_id(pubkey_hex: &str) -> Option<String> {
    previous_feed_id_in(APP_PATH, pubkey_hex)
}

/// [`previous_feed_id`] in the Radica served at `app_path`.
pub fn previous_feed_id_in(app_path: &str, pubkey_hex: &str) -> Option<String> {
    feed_id_under(&PREVIOUS_FEED_B58, app_path, pubkey_hex)
}

/// Stable feed id from feed v3 (`e2809fda…`) used as an external item-key prefix across re-keys.
pub fn item_key_feed_id(pubkey_hex: &str) -> Option<String> {
    item_key_feed_id_in(APP_PATH, pubkey_hex)
}

/// [`item_key_feed_id`] in the Radica served at `app_path`.
pub fn item_key_feed_id_in(app_path: &str, pubkey_hex: &str) -> Option<String> {
    feed_id_under(&ITEM_KEY_FEED_B58, app_path, pubkey_hex)
}

fn feed_id_under(code_b58: &str, app_path: &str, pubkey_hex: &str) -> Option<String> {
    let mut params = hex::decode(pubkey_hex).ok().filter(|k| k.len() == 32)?;
    params.extend_from_slice(app_path.as_bytes());
    Some(instance_id(code_b58, params))
}

/// The id of the log named `name`.
pub fn log_id(name: &str) -> String {
    log_id_in(APP_PATH, name)
}

/// [`log_id`] in the Radica served at `app_path`.
pub fn log_id_in(app_path: &str, name: &str) -> String {
    instance_id(&LOG_B58, format!("radica/{name}|{app_path}").into_bytes())
}

/// The media contracts a post's `media_uri` names (space-separated; `data:` URIs of older
/// posts and video refs are not contracts of their own).
fn media_ids(media_uri: &str) -> Vec<String> {
    media_uri
        .split(' ')
        .filter_map(|u| u.strip_prefix(MEDIA_PREFIX))
        .filter_map(|h| hex::decode(h).ok().filter(|b| b.len() == 32))
        .map(|b| instance_id(&MEDIA_B58, b))
        .collect()
}

/// What a post or profile shows, in order: media contract ids, and the `data:` image URIs
/// of older posts. Other refs (video, links) are left out.
fn attachments(media_uri: &str) -> Vec<String> {
    media_uri
        .split(' ')
        .filter_map(|u| {
            if u.starts_with("data:image/") {
                return Some(u.to_owned());
            }
            let h = u.strip_prefix(MEDIA_PREFIX)?;
            let b = hex::decode(h).ok().filter(|b| b.len() == 32)?;
            Some(instance_id(&MEDIA_B58, b))
        })
        .collect()
}

/// A repost's permalink, as `ui/src/repost.ts` `LINK_RE` finds it: the first
/// `…#post=<id>&author=<64 hex>` at the start of the caption or after whitespace.
static REPOST: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"(?:^|\s)(\S*#post=([A-Za-z0-9_-]{1,100})&author=([0-9a-f]{64}))(?:[^0-9a-f]|$)",
    )
    .expect("valid regex")
});

/// A caption that shares a post: its own words (`repostText`) and the shared post's
/// author key and id.
fn repost(caption: &str) -> Option<(String, &str, &str)> {
    let c = REPOST.captures(caption)?;
    let link = c.get(1)?;
    let rest = format!("{}{}", &caption[..link.start()], &caption[link.end()..]);
    let text = rest
        .lines()
        .map(|l| l.trim_end_matches([' ', '\t']))
        .collect::<Vec<_>>()
        .join("\n");
    Some((
        text.trim().to_owned(),
        c.get(3)?.as_str(),
        c.get(2)?.as_str(),
    ))
}

/// The `directory` log: every persona's hello.
pub fn directory_id() -> String {
    log_id("directory")
}

fn profile_link(pk: &str) -> String {
    format!("freenet:{WEBAPP_ID}/#user={pk}")
}

/// Radica's post permalink (`#post=<id>&author=<pubkey>`).
pub fn post_link(pk: &str, post_id: &str) -> String {
    format!("freenet:{WEBAPP_ID}/#post={post_id}&author={pk}")
}

// ---- wire types (trimmed from Radica, MIT) ----

#[derive(Deserialize)]
struct Profile {
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    bio: String,
    #[serde(default)]
    avatar_url: String,
}

#[derive(Deserialize)]
struct Comment {
    author: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    timestamp: u64,
}

#[derive(Deserialize)]
struct Post {
    id: String,
    #[serde(default)]
    caption: String,
    #[serde(default)]
    media_uri: Option<String>,
    #[serde(default)]
    location: Option<String>,
    #[serde(default)]
    event_date: Option<String>,
    #[serde(default)]
    is_nsfw: bool,
    #[serde(default)]
    timestamp: u64,
    #[serde(default)]
    comments: BTreeMap<String, Comment>,
}

#[derive(Deserialize)]
struct FeedState {
    owner: String,
    #[serde(default)]
    profile: Option<Profile>,
    #[serde(default)]
    posts: BTreeMap<String, Post>,
    #[serde(default)]
    following: BTreeSet<String>,
    #[serde(default)]
    deleted: BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct Entry {
    author: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    ts: u64,
    #[serde(default)]
    body: String,
}

#[derive(Deserialize)]
struct LogState {
    #[serde(default)]
    entries: BTreeMap<String, Entry>,
}

// ---- extractors ----

/// The derived feeds of `authors` (confirmed links), skipping `own_id` and keys that are
/// not 32 bytes of hex.
fn add_feeds<'a>(out: &mut Extracted, own_id: &str, authors: impl IntoIterator<Item = &'a str>) {
    add_feeds_in(APP_PATH, out, own_id, authors);
}

/// [`add_feeds`] with the feeds of the Radica served at `app_path`.
fn add_feeds_in<'a>(
    app_path: &str,
    out: &mut Extracted,
    own_id: &str,
    authors: impl IntoIterator<Item = &'a str>,
) {
    let mut seen: BTreeSet<String> = out.discovered.iter().map(|d| d.id.clone()).collect();
    seen.insert(own_id.to_owned());
    for id in authors.into_iter().filter_map(|a| feed_id_in(app_path, a)) {
        if seen.insert(id.clone()) {
            out.discovered.push(Discovered {
                id,
                candidate: false,
            });
        } else if let Some(d) = out.discovered.iter_mut().find(|d| d.id == id) {
            d.candidate = false;
        }
    }
}

/// The id of the log of post edits: Radica keeps a post as first published and applies
/// the newest edit by its author from here (`foldPostEdits` in its `shared/roomFold.js`).
pub fn post_edits_id() -> String {
    post_edits_id_in(APP_PATH)
}

/// [`post_edits_id`] in the Radica served at `app_path`.
pub fn post_edits_id_in(app_path: &str) -> String {
    log_id_in(app_path, "post-edits")
}

/// Post edits by `(author hex, post id)`: the newest caption.
pub type PostEdits = BTreeMap<(String, String), String>;

/// The `post-edits` log state → the newest edit of each post (by time, then entry id).
/// The log contract checks each entry's signature against its author, so an edit
/// applies only to its signer's posts.
pub fn post_edits(state: &[u8]) -> anyhow::Result<PostEdits> {
    #[derive(Deserialize)]
    struct Edit {
        r#type: String,
        post: String,
        caption: String,
    }
    let s: LogState = serde_json::from_slice(state).context("decoding Radica log state")?;
    let mut newest: BTreeMap<(String, String), (u64, &str, String)> = BTreeMap::new();
    for (key, e) in &s.entries {
        if *key != format!("{}:{}", e.author, e.id) {
            continue;
        }
        let Ok(b) = serde_json::from_str::<Edit>(&e.body) else {
            continue;
        };
        if b.r#type != "edit" || b.caption.chars().count() > 4000 {
            continue;
        }
        let k = (e.author.to_ascii_lowercase(), b.post);
        if newest
            .get(&k)
            .is_none_or(|(ts, id, _)| (e.ts, e.id.as_str()) >= (*ts, *id))
        {
            newest.insert(k, (e.ts, &e.id, b.caption));
        }
    }
    Ok(newest.into_iter().map(|(k, (_, _, c))| (k, c)).collect())
}

/// Log state → each entry author's feed. Nothing is indexed.
pub fn extract_log(id: &str, state: &[u8]) -> anyhow::Result<Extracted> {
    let mut out = Extracted::default();
    add_feeds(&mut out, id, log_authors(state)?.iter().map(String::as_str));
    Ok(out)
}

/// Log state → its entries' authors (hex keys, as written), each once.
pub fn log_authors(state: &[u8]) -> anyhow::Result<Vec<String>> {
    let s: LogState = serde_json::from_slice(state).context("decoding Radica log state")?;
    let authors: BTreeSet<String> = s.entries.into_values().map(|e| e.author).collect();
    Ok(authors.into_iter().collect())
}

/// A comment's text without its trailing `radica-reply:<author hex>:<comment id>` line
/// (`ui/src/commentThread.ts`), and the comment key it answers.
fn comment_reply(text: &str) -> (&str, Option<&str>) {
    let trimmed = text.trim_end();
    let (body, last) = trimmed.rsplit_once('\n').unwrap_or(("", trimmed));
    match last.strip_prefix("radica-reply:") {
        Some(key)
            if key.split_once(':').is_some_and(|(a, id)| {
                a.len() == 64
                    && a.bytes().all(|b| b.is_ascii_hexdigit())
                    && !id.is_empty()
                    && !id.contains(char::is_whitespace)
            }) =>
        {
            (body.trim_end(), Some(key))
        }
        _ => (text, None),
    }
}

/// Text with its Markdown images (`![alt](src)`) taken out, and what they show as
/// attachments: a `radica-media:` ref as its media contract, a `data:` image or an
/// `http(s)` URL as it is, a path into Radica's app as
/// `freenet:<app>/<path>`. Other sources are dropped.
fn embedded_images(text: &str) -> (String, Vec<String>) {
    let mut out = String::with_capacity(text.len());
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find("![") {
        let tail = &rest[i + 2..];
        let parsed = tail.find("](").and_then(|close| {
            let src_start = close + 2;
            let src_len = tail[src_start..].find(')')?;
            let src = &tail[src_start..src_start + src_len];
            (!tail[..close].contains('\n') && !src.contains(char::is_whitespace))
                .then_some((src, src_start + src_len + 1))
        });
        let Some((src, used)) = parsed else {
            out.push_str(&rest[..i + 2]);
            rest = tail;
            continue;
        };
        out.push_str(&rest[..i]);
        let hash = src
            .strip_prefix(MEDIA_PREFIX)
            .and_then(|h| hex::decode(h).ok())
            .filter(|b| b.len() == 32);
        let attachment = if let Some(b) = hash {
            Some(instance_id(&MEDIA_B58, b))
        } else if src.starts_with("data:image/")
            || src.starts_with("https://")
            || src.starts_with("http://")
        {
            Some(src.to_owned())
        } else if !src.contains(':') {
            let path = src.trim_start_matches("./").trim_start_matches('/');
            // The stock GIFs are in the assets container, the rest in the app.
            let container = if path.starts_with("gifs/") {
                ASSETS_ID
            } else {
                WEBAPP_ID
            };
            Some(format!("freenet:{container}/{path}"))
        } else {
            None
        };
        found.extend(attachment);
        rest = &tail[used..];
    }
    out.push_str(rest);
    (out.trim().to_owned(), found)
}

/// A caption without its article marker line.
fn caption_text(caption: &str) -> String {
    caption
        .lines()
        .filter(|l| !l.trim_start().starts_with(ARTICLE_PREFIX))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Feed state at `feed_id` → the profile, one `Peep` per post (deleted ones left out) and
/// one per comment, linking to the post. A post flagged `is_nsfw` and its comments are
/// NSFW. `#noindex` in the bio marks every doc noindex. Follows and commenters give their
/// feeds; captions, comments and the bio are scanned for links.
pub fn extract_feed(feed_id: &str, state: &[u8]) -> anyhow::Result<Extracted> {
    extract_feed_edited(feed_id, state, &PostEdits::new())
}

/// [`extract_feed`] with the posts' newest `edits` (from [`post_edits`]) in place of
/// their captions.
pub fn extract_feed_edited(
    feed_id: &str,
    state: &[u8],
    edits: &PostEdits,
) -> anyhow::Result<Extracted> {
    extract_feed_edited_in(APP_PATH, feed_id, state, edits)
}

/// [`extract_feed_edited`] for a feed of the Radica served at `app_path` (a testnet's,
/// see [`app_path_of_log`]): the feed's id, a repost's target and the feeds it names
/// are that build's.
pub fn extract_feed_edited_in(
    app_path: &str,
    feed_id: &str,
    state: &[u8],
    edits: &PostEdits,
) -> anyhow::Result<Extracted> {
    let s: FeedState = serde_json::from_slice(state).context("decoding Radica feed state")?;
    let pk = s.owner.to_ascii_lowercase();
    if feed_id_in(app_path, &pk).as_deref() != Some(feed_id)
        && previous_feed_id_in(app_path, &pk).as_deref() != Some(feed_id)
        && item_key_feed_id_in(app_path, &pk).as_deref() != Some(feed_id)
    {
        bail!("{feed_id} is not the Radica feed of its stated owner {pk:?}");
    }
    let noindex = s
        .profile
        .as_ref()
        .is_some_and(|p| p.bio.to_ascii_lowercase().contains("#noindex"));
    let name = s
        .profile
        .as_ref()
        .map(|p| p.display_name.trim())
        .filter(|n| !n.is_empty())
        .map_or_else(|| format!("Persona {}", &pk[..8]), str::to_owned);

    let mut links = LinkSet::new(feed_id);
    let mut docs = Vec::new();
    if let Some(p) = &s.profile {
        links.scan(p.bio.as_bytes());
        docs.push(Doc {
            item_key: "profile".into(),
            kind: DocKind::Profile,
            title: name.clone(),
            text: p.bio.clone(),
            link: profile_link(&pk),
            author: Some(pk.clone()),
            ts: None,
            noindex,
            nsfw: false,
            preview: None,
            media: None,
            reply_to: None,
            repost_of: None,
            attachments: attachments(&p.avatar_url),
        });
    }
    let mut commenters = BTreeSet::new();
    let mut shared_authors = BTreeSet::new();
    let mut media = Vec::new();
    for post in s.posts.values() {
        if s.deleted.contains_key(&post.id) {
            continue;
        }
        let images = media_ids(post.media_uri.as_deref().unwrap_or_default());
        let link = post_link(&pk, &post.id);
        let edited = edits.get(&(pk.clone(), post.id.clone()));
        let caption = caption_text(edited.unwrap_or(&post.caption));
        let (caption, repost_of) = match repost(&caption) {
            Some((words, author, id)) => {
                shared_authors.insert(author.to_owned());
                let shared = feed_id_in(app_path, author).map(|f| format!("{f}/post/{id}"));
                (words, shared)
            }
            None => (caption, None),
        };
        let (mut text, embedded) = embedded_images(&caption);
        for extra in [&post.location, &post.event_date].into_iter().flatten() {
            text.push('\n');
            text.push_str(extra);
        }
        links.scan(text.as_bytes());
        docs.push(Doc {
            item_key: format!("post/{}", post.id),
            kind: DocKind::Peep,
            title: name.clone(),
            text,
            link: link.clone(),
            author: Some(pk.clone()),
            ts: Some(post.timestamp),
            noindex,
            nsfw: post.is_nsfw,
            preview: images.first().cloned(),
            media: None,
            reply_to: None,
            repost_of,
            attachments: attachments(post.media_uri.as_deref().unwrap_or_default())
                .into_iter()
                .chain(embedded)
                .collect(),
        });
        media.extend(images);
        for (key, c) in &post.comments {
            let (text, parent) = comment_reply(&c.text);
            let (text, embedded) = embedded_images(text);
            // A reply to a comment answers that comment, if the post still has it.
            let reply_to = match parent {
                Some(p) if post.comments.contains_key(p) => format!("comment/{}/{p}", post.id),
                _ => format!("post/{}", post.id),
            };
            links.scan(text.as_bytes());
            commenters.insert(c.author.to_ascii_lowercase());
            docs.push(Doc {
                item_key: format!("comment/{}/{key}", post.id),
                kind: DocKind::Peep,
                title: format!("Comment on {name}"),
                text,
                link: link.clone(),
                author: Some(c.author.to_ascii_lowercase()),
                ts: Some(c.timestamp),
                noindex,
                nsfw: post.is_nsfw,
                preview: None,
                media: None,
                reply_to: Some(reply_to),
                repost_of: None,
                attachments: embedded,
            });
        }
    }
    let mut out = Extracted {
        docs,
        ..links.into_extracted()
    };
    if !noindex {
        out.names.extend(
            s.profile
                .as_ref()
                .and_then(|p| AuthorName::of(&pk, &p.display_name)),
        );
    }
    for id in media {
        if !out.discovered.iter().any(|d| d.id == id) {
            out.discovered.push(Discovered {
                id,
                candidate: false,
            });
        }
    }
    add_feeds_in(
        app_path,
        &mut out,
        feed_id,
        s.following
            .iter()
            .chain(&commenters)
            .chain(&shared_authors)
            .map(String::as_str),
    );
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALICE: &str = "357f237a0f63178b32ae40e6ebfca3f45edfc5fdfd20dacab46ab83385a1ba54";
    const BOB: &str = "1111111111111111111111111111111111111111111111111111111111111111";

    fn feed(owner: &str) -> serde_json::Value {
        serde_json::json!({
            "owner": owner,
            "profile": {"display_name": "Alice", "bio": "hi, see freenet:9y6dAXDaEwWqQN2K7DrLk2HKLNumkymZXgMGqKoUCBYm", "avatar_url": "", "updated_at": 1, "sig": "x"},
            "posts": {
                "p1": {"id": "p1", "author": owner, "category": "thought", "caption": "hello radica world", "timestamp": 5, "sig": "x",
                       "comments": {format!("{BOB}:c1"): {"id": "c1", "post_id": "p1", "author": BOB, "text": "nice post", "timestamp": 6, "sig": "x"}}},
                "p2": {"id": "p2", "author": owner, "category": "moment", "caption": "spicy\nradica-article:abcd", "is_nsfw": true, "timestamp": 7, "sig": "x",
                       "media_uri": format!("radica-media:{} data:image/png;base64,AAAA radica-media:{}", "ab".repeat(32), "cd".repeat(32))},
                "p3": {"id": "p3", "author": owner, "category": "thought", "caption": "deleted", "timestamp": 8, "sig": "x"}
            },
            "following": [BOB],
            "deleted": {"p3": {"sig": "x"}}
        })
    }

    #[test]
    fn ids_match_radica() {
        // log.wasm v4 directory id (TASK-148); feed v3 stays as the stable item-key prefix.
        assert_eq!(
            directory_id(),
            "C1YAvpMCrMzAwKYdzFyaVF5nZTuGF1Y2nt1kgXPGgUP2"
        );
        assert_eq!(
            item_key_feed_id(ALICE).unwrap(),
            "5WJxqQyWJeJPpYSzPrmgSvDhHVoTGQphsbmMmT8D5J9M"
        );
        assert_ne!(feed_id(ALICE), previous_feed_id(ALICE));
        assert_ne!(previous_feed_id(ALICE), item_key_feed_id(ALICE));
        // The directory log and a feed, as Radica's UI derives them.
        assert_eq!(kind_of(&FEED_B58), Some(RadicaKind::Feed));
        assert_eq!(kind_of(&LOG_B58), Some(RadicaKind::Log));
        assert!(feed_id("abc").is_none());
        assert_ne!(feed_id(ALICE), feed_id(BOB));
        assert_ne!(directory_id(), log_id("handles"));
    }

    #[test]
    fn other_builds_bind_their_own_path() {
        let testnet = "/v1/contract/web/9y6dAXDaEwWqQN2K7DrLk2HKLNumkymZXgMGqKoUCBYm/";
        let params = format!("radica/directory|{testnet}");
        assert_eq!(app_path_of_log(params.as_bytes()), Some(testnet));
        assert_eq!(
            app_path_of_log(format!("radica/directory|{APP_PATH}").as_bytes()),
            Some(APP_PATH)
        );
        for bad in [
            "radica/directory",
            "radica/|/v1/contract/web/x/",
            "other/x|/v1/contract/web/x/",
            "radica/d|/v1/contract/web//",
        ] {
            assert_eq!(app_path_of_log(bad.as_bytes()), None, "{bad}");
        }
        assert_eq!(log_id_in(APP_PATH, "directory"), directory_id());
        assert_eq!(feed_id_in(APP_PATH, ALICE), feed_id(ALICE));
        assert_eq!(post_edits_id_in(APP_PATH), post_edits_id());
        assert_ne!(log_id_in(testnet, "directory"), directory_id());
        assert_ne!(feed_id_in(testnet, ALICE), feed_id(ALICE));
        assert_ne!(previous_feed_id_in(testnet, ALICE), previous_feed_id(ALICE));
    }

    #[test]
    fn feed_docs_and_links() {
        let id = feed_id(ALICE).unwrap();
        let state = serde_json::to_vec(&feed(ALICE)).unwrap();
        let ex = extract_feed(&id, &state).unwrap();
        let docs: Vec<(&str, &str, &str, bool)> = ex
            .docs
            .iter()
            .map(|d| {
                (
                    d.item_key.as_str(),
                    d.text.as_str(),
                    d.link.as_str(),
                    d.nsfw,
                )
            })
            .collect();
        let p1 = post_link(ALICE, "p1");
        let p2 = post_link(ALICE, "p2");
        assert_eq!(
            docs,
            [
                (
                    "profile",
                    "hi, see freenet:9y6dAXDaEwWqQN2K7DrLk2HKLNumkymZXgMGqKoUCBYm",
                    &*profile_link(ALICE),
                    false
                ),
                ("post/p1", "hello radica world", &*p1, false),
                (&*format!("comment/p1/{BOB}:c1"), "nice post", &*p1, false),
                ("post/p2", "spicy", &*p2, true),
            ]
        );
        assert_eq!(p1, format!("freenet:{WEBAPP_ID}/#post=p1&author={ALICE}"));
        assert_eq!(ex.docs[1].title, "Alice");
        assert_eq!(ex.docs[2].author.as_deref(), Some(BOB));
        assert_eq!(
            ex.names,
            AuthorName::of(ALICE, "Alice")
                .into_iter()
                .collect::<Vec<_>>()
        );
        let found: Vec<&str> = ex.discovered.iter().map(|d| d.id.as_str()).collect();
        assert!(found.contains(&"9y6dAXDaEwWqQN2K7DrLk2HKLNumkymZXgMGqKoUCBYm"));
        assert!(found.contains(&feed_id(BOB).unwrap().as_str()));
        assert!(!found.contains(&id.as_str()));
        // A post previews its first image contract; every one is followed.
        let imgs = media_ids(&format!(
            "radica-media:{} x radica-media:{}",
            "ab".repeat(32),
            "cd".repeat(32)
        ));
        assert_eq!(imgs.len(), 2);
        assert_eq!(ex.docs[3].preview.as_ref(), Some(&imgs[0]));
        assert!(found.contains(&imgs[1].as_str()));
        assert_eq!(ex.docs[1].preview, None);
        // Replies name their post; posts list every image, inline ones too.
        assert_eq!(ex.docs[2].reply_to.as_deref(), Some("post/p1"));
        assert_eq!(ex.docs[1].reply_to, None);
        assert_eq!(
            ex.docs[3].attachments,
            [
                imgs[0].clone(),
                "data:image/png;base64,AAAA".into(),
                imgs[1].clone()
            ]
        );
    }

    #[test]
    fn replies_to_comments() {
        let mut f = feed(ALICE);
        let c2 = serde_json::json!({"id": "c2", "post_id": "p1", "author": ALICE,
            "text": format!(">sure\nradica-reply:{BOB}:c1\n"), "timestamp": 7, "sig": "x"});
        let c3 = serde_json::json!({"id": "c3", "post_id": "p1", "author": ALICE,
            "text": format!("radica-reply:{BOB}:gone"), "timestamp": 8, "sig": "x"});
        f["posts"]["p1"]["comments"][format!("{ALICE}:c2")] = c2;
        f["posts"]["p1"]["comments"][format!("{ALICE}:c3")] = c3;
        let id = feed_id(ALICE).unwrap();
        let ex = extract_feed(&id, &serde_json::to_vec(&f).unwrap()).unwrap();
        let doc = |k: String| ex.docs.iter().find(|d| d.item_key == k).unwrap();
        let c2 = doc(format!("comment/p1/{ALICE}:c2"));
        assert_eq!(c2.text, ">sure");
        assert_eq!(c2.reply_to, Some(format!("comment/p1/{BOB}:c1")));
        // Its parent is gone: it answers the post.
        let c3 = doc(format!("comment/p1/{ALICE}:c3"));
        assert_eq!(
            (c3.text.as_str(), c3.reply_to.as_deref()),
            ("", Some("post/p1"))
        );
        assert_eq!(super::comment_reply("no marker").1, None);
        assert_eq!(super::comment_reply("x\nradica-reply:short:c1").1, None);
    }

    #[test]
    fn images_in_text_become_attachments() {
        let (text, found) = embedded_images(&format!(
            "look ![gif](./gifs/applause-clap.gif) and ![image](radica-media:{}) ![x](data:image/png;base64,AA) ![y](javascript:x) !not [a](b)",
            "ab".repeat(32)
        ));
        assert_eq!(text, "look  and    !not [a](b)");
        assert_eq!(
            found,
            [
                format!("freenet:{ASSETS_ID}/gifs/applause-clap.gif"),
                media_ids(&format!("radica-media:{}", "ab".repeat(32)))[0].clone(),
                "data:image/png;base64,AA".to_owned(),
            ]
        );
    }

    #[test]
    fn reposts_name_the_shared_post() {
        let mut f = feed(ALICE);
        let shared = format!("/v1/contract/web/{WEBAPP_ID}/#post=post_1_ab-c&author={BOB}");
        f["posts"]["p4"] = serde_json::json!({"id": "p4", "author": ALICE, "caption": shared, "timestamp": 9, "sig": "x"});
        f["posts"]["p5"] = serde_json::json!({"id": "p5", "author": ALICE,
            "caption": format!("so true  \n\n{shared}"), "timestamp": 10, "sig": "x"});
        let id = feed_id(ALICE).unwrap();
        let ex = extract_feed(&id, &serde_json::to_vec(&f).unwrap()).unwrap();
        let doc = |k: &str| ex.docs.iter().find(|d| d.item_key == k).unwrap();
        let target = Some(format!("{}/post/post_1_ab-c", feed_id(BOB).unwrap()));
        assert_eq!(
            (doc("post/p4").text.as_str(), &doc("post/p4").repost_of),
            ("", &target)
        );
        assert_eq!(
            (doc("post/p5").text.as_str(), &doc("post/p5").repost_of),
            ("so true", &target)
        );
        assert_eq!(doc("post/p1").repost_of, None);
        assert!(
            ex.discovered
                .iter()
                .any(|d| Some(&d.id) == feed_id(BOB).as_ref())
        );
        // Not a permalink: a longer key, or one glued to a word.
        assert!(repost(&format!("#post=x&author={BOB}0")).is_none());
        assert!(repost(&format!("x#post=x&author={BOB}")).is_some());
        assert!(repost(&format!("see{}", "#post=x&author=12")).is_none());
    }

    #[test]
    fn the_newest_edit_by_the_author_replaces_a_caption() {
        let edit = |author: &str, id: &str, ts: u64, post: &str, caption: &str| {
            let body =
                serde_json::json!({"type": "edit", "post": post, "caption": caption}).to_string();
            (
                format!("{author}:{id}"),
                serde_json::json!({"author": author, "id": id, "ts": ts, "body": body, "sig": "x"}),
            )
        };
        let entries: serde_json::Map<_, _> = [
            edit(ALICE, "e1", 5, "p1", "first edit"),
            edit(ALICE, "e2", 6, "p1", "second edit"),
            edit(BOB, "e3", 9, "p1", "not bob's post"),
        ]
        .into_iter()
        .collect();
        let mut state = serde_json::json!({"entries": entries});
        // Filed under another author's key: ignored.
        state["entries"][format!("{BOB}:e4")] = edit(ALICE, "e4", 9, "p1", "forged").1;
        let edits = post_edits(&serde_json::to_vec(&state).unwrap()).unwrap();
        let id = feed_id(ALICE).unwrap();
        let f = serde_json::to_vec(&feed(ALICE)).unwrap();
        let ex = extract_feed_edited(&id, &f, &edits).unwrap();
        let p1 = ex.docs.iter().find(|d| d.item_key == "post/p1").unwrap();
        assert_eq!(p1.text, "second edit");
        assert_ne!(post_edits_id(), log_id("handles"));
    }

    #[test]
    fn a_feed_must_be_its_owners() {
        let state = serde_json::to_vec(&feed(ALICE)).unwrap();
        assert!(extract_feed(&feed_id(BOB).unwrap(), &state).is_err());
        assert!(extract_feed(&feed_id(ALICE).unwrap(), &state).is_ok());
        // A persona's feed under the previous build (v4) or item-key build (v3) is still theirs.
        assert!(extract_feed(&previous_feed_id(ALICE).unwrap(), &state).is_ok());
        assert!(extract_feed(&item_key_feed_id(ALICE).unwrap(), &state).is_ok());
    }

    #[test]
    fn a_testnet_feed_reads_under_its_own_path() {
        let testnet = "/v1/contract/web/9y6dAXDaEwWqQN2K7DrLk2HKLNumkymZXgMGqKoUCBYm/";
        let mut f = feed(ALICE);
        let shared = format!("/v1/contract/web/{WEBAPP_ID}/#post=post_1_ab-c&author={BOB}");
        f["posts"]["p4"] = serde_json::json!({"id": "p4", "author": ALICE, "caption": shared, "timestamp": 9, "sig": "x"});
        let state = serde_json::to_vec(&f).unwrap();
        let none = PostEdits::new();
        let id = feed_id_in(testnet, ALICE).unwrap();
        // The published path refuses the testnet's feed, the testnet's path takes it.
        assert!(extract_feed_edited(&id, &state, &none).is_err());
        let ex = extract_feed_edited_in(testnet, &id, &state, &none).unwrap();
        // The previous build's id under that path, too; another owner's or the published one not.
        let previous = previous_feed_id_in(testnet, ALICE).unwrap();
        assert!(extract_feed_edited_in(testnet, &previous, &state, &none).is_ok());
        assert!(extract_feed_edited_in(testnet, &feed_id(ALICE).unwrap(), &state, &none).is_err());
        assert!(
            extract_feed_edited_in(testnet, &feed_id_in(testnet, BOB).unwrap(), &state, &none)
                .is_err()
        );
        // A repost names the shared post in the testnet's feed, and follows are its feeds.
        let p4 = ex.docs.iter().find(|d| d.item_key == "post/p4").unwrap();
        let bob = feed_id_in(testnet, BOB).unwrap();
        assert_eq!(p4.repost_of, Some(format!("{bob}/post/post_1_ab-c")));
        assert!(ex.discovered.iter().any(|d| d.id == bob));
        assert!(
            !ex.discovered
                .iter()
                .any(|d| Some(&d.id) == feed_id(BOB).as_ref())
        );
    }

    #[test]
    fn the_published_path_reads_as_before() {
        let mut f = feed(ALICE);
        let shared = format!("/v1/contract/web/{WEBAPP_ID}/#post=post_1_ab-c&author={BOB}");
        f["posts"]["p4"] = serde_json::json!({"id": "p4", "author": ALICE, "caption": shared, "timestamp": 9, "sig": "x"});
        let state = serde_json::to_vec(&f).unwrap();
        let none = PostEdits::new();
        let id = feed_id(ALICE).unwrap();
        let a = extract_feed_edited(&id, &state, &none).unwrap();
        let b = extract_feed_edited_in(APP_PATH, &id, &state, &none).unwrap();
        let key = |ex: &Extracted| {
            (
                ex.docs
                    .iter()
                    .map(|d| (d.item_key.clone(), d.repost_of.clone(), d.text.clone()))
                    .collect::<Vec<_>>(),
                ex.discovered
                    .iter()
                    .map(|d| d.id.clone())
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(key(&a), key(&b));
        assert_eq!(
            a.docs
                .iter()
                .find(|d| d.item_key == "post/p4")
                .unwrap()
                .repost_of,
            Some(format!("{}/post/post_1_ab-c", feed_id(BOB).unwrap()))
        );
    }

    #[test]
    fn log_authors_become_feeds() {
        let state = serde_json::json!({"entries": {
            format!("{ALICE}:1"): {"author": ALICE, "id": "1", "ts": 1, "body": "{}", "sig": "x"},
            format!("{BOB}:1"): {"author": BOB, "id": "1", "ts": 1, "body": "{}", "sig": "x"},
            "bad:1": {"author": "bad", "id": "1", "ts": 1, "body": "{}", "sig": "x"}
        }});
        let ex = extract_log(&directory_id(), &serde_json::to_vec(&state).unwrap()).unwrap();
        let found: BTreeSet<String> = ex.discovered.into_iter().map(|d| d.id).collect();
        assert_eq!(
            found,
            BTreeSet::from([feed_id(ALICE).unwrap(), feed_id(BOB).unwrap()])
        );
        assert!(ex.docs.is_empty());
    }
}

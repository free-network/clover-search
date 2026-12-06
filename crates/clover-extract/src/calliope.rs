//! Calliope (web app `DPZS3nma…`): an imageboard on Freenet.
//!
//! Read from the app's `app.js` and its contracts as reconstructed in `freenet-rev`
//! (2026-12-01; the code hashes are the ones the live `app.js` names):
//! - a **board** contract per `(admin key, slug)`, params `0x01 ‖ admin ‖ utf8(slug)`, CBOR
//!   `{threads: [{thread, nonce, bump, replies, created_ms, title, preview, thumb}], …}`;
//! - a **thread** contract per thread, params `0x01 ‖ admin ‖ nonce16 ‖ utf8(slug)`, CBOR
//!   `{posts: [{seq, nonce, kind, name, trip, body, image, created_ms}], removals}`.
//!
//! The `@boards` board is the board registry: each entry's title is a slug and its preview
//! `label ␟ description ␟ nsfw(0/1) ␟ signature`. The app shows every registry entry as a
//! board (first per slug by bump), next to its built-in `general` and `random`. `@rooms`
//! and its `@chat` threads are chat rooms and are not indexed (like River messages).
//!
//! Byte fields are CBOR arrays of integers. Nothing is signed by posters; the node checked
//! every state with the contract.

use std::collections::HashMap;
use std::sync::LazyLock;

use anyhow::{Context, bail};
use freenet_stdlib::prelude::{ContractKey, Parameters};
use serde::Deserialize;

use super::links::LinkSet;
use super::{Discovered, Doc, DocKind, Extracted};

/// The Calliope web app; boards and threads link into it.
pub const WEBAPP_ID: &str = "DPZS3nmaS8XRqLufy3cq4t2DWkfG8k22gi8jcbykRzAH";

/// The board admin key every board and thread is keyed to (`app.js` `vo`).
const ADMIN: &str = "1bd0be8881d887d02fd56c3c800e736b8fb18e6faf8987fafbc4677fea785b5f";

const BOARD_CODE_HASH: &str = "22ab1dd66e1128ccbe678b8a8203f39c9aebd06c6b45f12bef1a2c12a893ea36";
const THREAD_CODE_HASH: &str = "27581540617754e5e4440eabad77c3e6bef05cb82fa33570d788b71257981a9a";
/// `freepic_blob`: one uploaded image (raw bytes). Recognized so it is never indexed.
const BLOB_CODE_HASH: &str = "00f3920a73aa993aa2a8d3d7032836f9b170ba396236e3c386070611b0ce7654";

/// The board registry's slug (`app.js` `C_`).
pub const REGISTRY: &str = "@boards";
/// The chat rooms' registry and thread tag.
const ROOMS: &str = "@rooms";
const CHAT: &str = "@chat";

/// The app's built-in boards and whether they are NSFW (`app.js` `ut`). Registry entries
/// for these slugs are left out.
// ponytail: built-ins keep their built-in meta; the app lets an admin-signed registry
// entry change it (verify `calliope-board-meta-v1` signatures if that ever happens).
const BUILTIN: [(&str, &str, &str, bool); 2] = [
    ("general", "/general/", "Anything at all.", false),
    (
        "random",
        "/random/",
        "Fewer rules. Assume anything here is not safe for work.",
        true,
    ),
];

/// Field separator in a registry entry's preview (U+001F).
const SEP: char = '\u{1f}';

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CalliopeKind {
    Board,
    Thread,
    /// An image: nothing is indexed or followed.
    Blob,
}

fn b58_of_hex(h: &str) -> String {
    bs58::encode(hex::decode(h).expect("code hash constant is hex")).into_string()
}

static BOARD_B58: LazyLock<String> = LazyLock::new(|| b58_of_hex(BOARD_CODE_HASH));
static THREAD_B58: LazyLock<String> = LazyLock::new(|| b58_of_hex(THREAD_CODE_HASH));
static BLOB_B58: LazyLock<String> = LazyLock::new(|| b58_of_hex(BLOB_CODE_HASH));
static ADMIN_BYTES: LazyLock<Vec<u8>> =
    LazyLock::new(|| hex::decode(ADMIN).expect("admin key constant is hex"));

/// Base58 code hash of every Calliope contract kind we read.
pub fn code_hashes() -> [(CalliopeKind, String); 3] {
    [
        (CalliopeKind::Board, BOARD_B58.clone()),
        (CalliopeKind::Thread, THREAD_B58.clone()),
        (CalliopeKind::Blob, BLOB_B58.clone()),
    ]
}

/// The Calliope contract kind with this base58 code hash, if any.
pub fn kind_of(code_hash: &str) -> Option<CalliopeKind> {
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

fn prefix() -> Vec<u8> {
    let mut p = vec![1];
    p.extend_from_slice(&ADMIN_BYTES);
    p
}

/// The board `slug`'s id.
pub fn board_id(slug: &str) -> String {
    let mut p = prefix();
    p.extend_from_slice(slug.as_bytes());
    instance_id(&BOARD_B58, p)
}

/// The id of the thread with this nonce on board `slug`.
pub fn thread_id(slug: &str, nonce: &[u8; 16]) -> String {
    let mut p = prefix();
    p.extend_from_slice(nonce);
    p.extend_from_slice(slug.as_bytes());
    instance_id(&THREAD_B58, p)
}

/// The board registry's id, and the built-in boards': the seeds.
pub fn seed_ids() -> Vec<String> {
    std::iter::once(REGISTRY)
        .chain(BUILTIN.iter().map(|b| b.0))
        .map(board_id)
        .collect()
}

/// The slug in a board's or thread's parameters, `None` if they are not keyed to the admin.
pub fn slug_of(kind: CalliopeKind, params: &[u8]) -> Option<String> {
    let rest = params.strip_prefix(prefix().as_slice())?;
    let rest = match kind {
        CalliopeKind::Board => rest,
        CalliopeKind::Thread => rest.get(16..)?,
        CalliopeKind::Blob => return None,
    };
    String::from_utf8(rest.to_vec()).ok()
}

/// The app's routes accept these slugs only (`app.js` `Uy`).
fn routable(slug: &str) -> bool {
    (1..=24).contains(&slug.len())
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

fn board_link(slug: &str) -> String {
    format!("freenet:{WEBAPP_ID}/#/b/{slug}")
}

/// The app's page of one image (`#/m/<hash hex>`), from a blob's parameters (its hash).
pub fn media_link(params: &[u8]) -> String {
    format!("freenet:{WEBAPP_ID}/#/m/{}", hex::encode(params))
}

/// The blob holding the image with this hash.
pub fn blob_id(hash: &[u8; 32]) -> String {
    instance_id(&BLOB_B58, hash.to_vec())
}

/// A thread's page (`#/b/<slug>/t/<thread id>`); the app has no per-post link.
pub fn thread_link(slug: &str, thread: &str) -> String {
    format!("freenet:{WEBAPP_ID}/#/b/{slug}/t/{thread}")
}

// ---- wire types ----

#[derive(Deserialize)]
struct Entry {
    thread: [u8; 32],
    nonce: [u8; 16],
    #[serde(default)]
    bump: u64,
    #[serde(default)]
    created_ms: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    preview: String,
}

#[derive(Deserialize)]
struct BoardState {
    #[serde(default)]
    threads: Vec<Entry>,
}

#[derive(Deserialize)]
struct Image {
    thumb: [u8; 32],
    full: [u8; 32],
}

#[derive(Deserialize)]
struct Post {
    #[serde(default)]
    image: Option<Image>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    created_ms: u64,
}

#[derive(Deserialize)]
struct ThreadState {
    #[serde(default)]
    posts: Vec<Post>,
}

fn board_state(state: &[u8]) -> anyhow::Result<BoardState> {
    ciborium::from_reader(state).context("decoding Calliope board state")
}

/// A board as the app lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Board {
    pub slug: String,
    pub label: String,
    pub description: String,
    pub nsfw: bool,
}

/// The built-in boards, then the registry's (first entry per slug by bump, as the app's
/// `M_` reads them; malformed and built-in slugs left out).
pub fn boards(registry_state: Option<&[u8]>) -> anyhow::Result<Vec<Board>> {
    let mut out: Vec<Board> = BUILTIN
        .iter()
        .map(|&(slug, label, description, nsfw)| Board {
            slug: slug.into(),
            label: label.into(),
            description: description.into(),
            nsfw,
        })
        .collect();
    let Some(state) = registry_state else {
        return Ok(out);
    };
    let mut entries = board_state(state)?.threads;
    entries.sort_by_key(|e| e.bump);
    for e in entries {
        let slug = e.title.trim();
        let ok = (1..=32).contains(&slug.len())
            && slug
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        let parts: Vec<&str> = e.preview.split(SEP).collect();
        if !ok || parts.len() < 3 || out.iter().any(|b| b.slug == slug) {
            continue;
        }
        out.push(Board {
            slug: slug.into(),
            label: Some(parts[0].trim())
                .filter(|l| !l.is_empty())
                .map_or_else(|| format!("/{slug}/"), str::to_owned),
            description: Some(parts[1].trim())
                .filter(|d| !d.is_empty())
                .map_or_else(|| format!("The {slug} board."), str::to_owned),
            nsfw: parts[2].trim() == "1",
        });
    }
    Ok(out)
}

/// Whether board `slug` is NSFW, per [`boards`].
pub fn is_nsfw(boards: &[Board], slug: &str) -> bool {
    boards.iter().any(|b| b.slug == slug && b.nsfw)
}

fn confirmed(ids: impl IntoIterator<Item = String>, own_id: &str) -> Vec<Discovered> {
    let mut out: Vec<Discovered> = Vec::new();
    for id in ids {
        if id != own_id && !out.iter().any(|d| d.id == id) {
            out.push(Discovered {
                id,
                candidate: false,
            });
        }
    }
    out
}

/// A board's state → for the registry, one `Page` per routable board (label, description)
/// and every board's id; for `@rooms`, nothing; for a board, one `Page` per thread (title,
/// preview) and every thread's id. NSFW is set by the caller ([`is_nsfw`]) except on the
/// registry's own docs. `slug` comes from the parameters ([`slug_of`]).
pub fn extract_board(id: &str, slug: &str, state: &[u8]) -> anyhow::Result<Extracted> {
    if slug == ROOMS {
        return Ok(Extracted::default());
    }
    let mut links = LinkSet::new(id);
    let mut docs = Vec::new();
    let found: Vec<String> = if slug == REGISTRY {
        let boards = boards(Some(state))?;
        for b in boards.iter().filter(|b| routable(&b.slug)) {
            links.scan(b.description.as_bytes());
            docs.push(Doc {
                item_key: format!("board/{}", b.slug),
                kind: DocKind::Page,
                title: b.label.clone(),
                text: b.description.clone(),
                link: board_link(&b.slug),
                author: None,
                ts: None,
                noindex: false,
                nsfw: b.nsfw,
                preview: None,
                media: None,
                reply_to: None,
                repost_of: None,
                attachments: Vec::new(),
            });
        }
        boards.iter().map(|b| board_id(&b.slug)).collect()
    } else {
        let mut s = board_state(state)?;
        // A board may list a thread more than once: keep its latest bump.
        s.threads.sort_by_key(|e| std::cmp::Reverse(e.bump));
        let mut seen = std::collections::HashSet::new();
        s.threads.retain(|e| seen.insert(e.nonce));
        for e in &s.threads {
            let thread = thread_id(slug, &e.nonce);
            if routable(slug) {
                links.scan(e.title.as_bytes());
                links.scan(e.preview.as_bytes());
                docs.push(Doc {
                    item_key: format!("thread/{thread}"),
                    kind: DocKind::Page,
                    title: e.title.clone(),
                    text: e.preview.clone(),
                    link: thread_link(slug, &bs58::encode(e.thread).into_string()),
                    author: None,
                    ts: Some(e.created_ms),
                    noindex: false,
                    nsfw: false,
                    preview: None,
                    media: None,
                    reply_to: None,
                    repost_of: None,
                    attachments: Vec::new(),
                });
            }
        }
        s.threads
            .iter()
            .map(|e| thread_id(slug, &e.nonce))
            .collect()
    };
    let mut out = Extracted {
        docs,
        ..links.into_extracted()
    };
    for d in confirmed(found, id) {
        if !out.discovered.iter().any(|x| x.id == d.id) {
            out.discovered.push(d);
        }
    }
    Ok(out)
}

/// A thread's state on board `slug` → one `Peep` per post with text or an image (by its
/// name, linking to the thread, previewing the image's thumbnail blob), and the posts'
/// image blobs. `@chat` threads give nothing. NSFW is set by the caller.
pub fn extract_thread(id: &str, slug: &str, state: &[u8]) -> anyhow::Result<Extracted> {
    if slug == CHAT || !routable(slug) {
        return Ok(Extracted::default());
    }
    let s: ThreadState = ciborium::from_reader(state).context("decoding Calliope thread state")?;
    let mut links = LinkSet::new(id);
    let mut docs = Vec::new();
    let mut blobs = Vec::new();
    for (i, p) in s.posts.iter().enumerate() {
        if let Some(im) = &p.image {
            blobs.push(blob_id(&im.thumb));
            blobs.push(blob_id(&im.full));
        }
        if p.body.trim().is_empty() && p.image.is_none() {
            continue;
        }
        links.scan(p.body.as_bytes());
        let name = Some(p.name.trim())
            .filter(|n| !n.is_empty())
            .unwrap_or("Anonymous");
        docs.push(Doc {
            item_key: format!("post/{i}/{}", p.created_ms),
            kind: DocKind::Peep,
            title: format!("{name} in /{slug}/"),
            text: p.body.clone(),
            link: thread_link(slug, id),
            author: None,
            ts: Some(p.created_ms),
            noindex: false,
            nsfw: false,
            preview: p.image.as_ref().map(|im| blob_id(&im.thumb)),
            media: None,
            reply_to: None,
            repost_of: None,
            attachments: Vec::new(),
        });
    }
    let mut out = Extracted {
        docs,
        ..links.into_extracted()
    };
    for d in confirmed(blobs, id) {
        if !out.discovered.iter().any(|x| x.id == d.id) {
            out.discovered.push(d);
        }
    }
    Ok(out)
}

/// Board slug → NSFW, for the caller to mark a board's or thread's docs.
pub fn nsfw_map(boards: &[Board]) -> HashMap<String, bool> {
    boards.iter().map(|b| (b.slug.clone(), b.nsfw)).collect()
}

/// Fails unless `kind`'s params are keyed to the admin.
pub fn require_slug(kind: CalliopeKind, id: &str, params: Option<&[u8]>) -> anyhow::Result<String> {
    let Some(params) = params else {
        bail!("Calliope {kind:?} {id} has no stored parameters");
    };
    slug_of(kind, params)
        .with_context(|| format!("Calliope {kind:?} {id}: parameters not keyed to the admin"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Serialize;

    #[derive(Serialize)]
    struct E {
        thread: [u8; 32],
        nonce: [u8; 16],
        bump: u64,
        replies: u64,
        created_ms: u64,
        title: String,
        preview: String,
        thumb: Option<[u8; 32]>,
    }

    fn cbor<T: Serialize>(v: &T) -> Vec<u8> {
        let mut out = Vec::new();
        ciborium::into_writer(v, &mut out).unwrap();
        out
    }

    fn entry(n: u8, bump: u64, title: &str, preview: &str) -> E {
        E {
            thread: [n; 32],
            nonce: [n; 16],
            bump,
            replies: 0,
            created_ms: 1000 * u64::from(n),
            title: title.into(),
            preview: preview.into(),
            thumb: None,
        }
    }

    #[derive(Serialize)]
    struct B {
        threads: Vec<E>,
        removals: Vec<u8>,
        pins: Vec<u8>,
    }

    fn board(threads: Vec<E>) -> Vec<u8> {
        cbor(&B {
            threads,
            removals: vec![],
            pins: vec![],
        })
    }

    #[test]
    fn ids_match_calliope() {
        assert_eq!(
            seed_ids()[0],
            "A4S7VkLgpd3JnyogFyyf5uFFArNjUrjGpswb7fH3VPSJ",
            "the @boards registry"
        );
        // Checked against the network (2026-12-01): the general board.
        assert_eq!(
            board_id("general"),
            "9RHRiFk4vRy9zKxQNMjubJopgUG9WbQBCfDxnGYUXtsu"
        );
        let mut params = prefix();
        params.extend_from_slice(b"videogames");
        assert_eq!(
            slug_of(CalliopeKind::Board, &params).as_deref(),
            Some("videogames")
        );
        assert_eq!(slug_of(CalliopeKind::Board, b"\x01nope"), None);
        assert_eq!(kind_of(&THREAD_B58), Some(CalliopeKind::Thread));
    }

    #[test]
    fn registry_lists_boards() {
        let reg = board(vec![
            entry(3, 30, "videogames", "/v/\u{1f}Games.\u{1f}0\u{1f}"),
            entry(4, 40, "videogames", "/dup/\u{1f}Later.\u{1f}1\u{1f}"),
            entry(5, 50, "lewd", "\u{1f}\u{1f}1\u{1f}sig"),
            entry(6, 60, "general", "/hijack/\u{1f}x\u{1f}1\u{1f}"),
            entry(7, 70, "Bad Slug", "a\u{1f}b\u{1f}0"),
        ]);
        let bs = boards(Some(&reg)).unwrap();
        let slugs: Vec<(&str, &str, bool)> = bs
            .iter()
            .map(|b| (b.slug.as_str(), b.label.as_str(), b.nsfw))
            .collect();
        assert_eq!(
            slugs,
            [
                ("general", "/general/", false),
                ("random", "/random/", true),
                ("videogames", "/v/", false),
                ("lewd", "/lewd/", true),
            ]
        );
        let ex = extract_board("R", REGISTRY, &reg).unwrap();
        assert_eq!(ex.docs.len(), 4);
        assert_eq!(
            ex.docs[2].link,
            format!("freenet:{WEBAPP_ID}/#/b/videogames")
        );
        assert!(ex.docs[3].nsfw);
        assert!(ex.discovered.iter().any(|d| d.id == board_id("lewd")));
    }

    #[test]
    fn a_thread_listed_twice_is_one_doc() {
        let st = board(vec![
            entry(9, 1, "Old title", "old"),
            entry(8, 2, "Other", "x"),
            entry(9, 5, "New title", "new"),
        ]);
        let ex = extract_board("B", "videogames", &st).unwrap();
        let titles: Vec<&str> = ex.docs.iter().map(|d| d.title.as_str()).collect();
        assert_eq!(titles, ["New title", "Other"]);
    }

    #[test]
    fn board_threads_and_posts() {
        let st = board(vec![entry(9, 1, "Best game?", "I think it is Tetris.")]);
        let ex = extract_board("B", "videogames", &st).unwrap();
        let t = thread_id("videogames", &[9; 16]);
        assert_eq!(ex.docs.len(), 1);
        assert_eq!(ex.docs[0].title, "Best game?");
        assert_eq!(
            ex.docs[0].link,
            thread_link("videogames", &bs58::encode([9u8; 32]).into_string())
        );
        assert_eq!(ex.discovered[0].id, t);

        #[derive(Serialize)]
        struct P {
            seq: u64,
            nonce: [u8; 8],
            kind: u8,
            name: String,
            trip: Option<String>,
            body: String,
            image: Option<Im>,
            created_ms: u64,
        }
        #[derive(Serialize)]
        struct Im {
            thumb: [u8; 32],
            full: [u8; 32],
            width: u16,
            height: u16,
            bytes: u32,
        }
        #[derive(Serialize)]
        struct T {
            posts: Vec<P>,
            removals: Vec<u8>,
        }
        let p = |name: &str, body: &str| P {
            seq: 1,
            nonce: [1; 8],
            kind: 1,
            name: name.into(),
            trip: None,
            body: body.into(),
            image: None,
            created_ms: 5,
        };
        let st = cbor(&T {
            posts: vec![
                p("", "I think it is Tetris."),
                p("bob", "  "),
                p("ann", "Doom"),
                P {
                    image: Some(Im {
                        thumb: [7; 32],
                        full: [8; 32],
                        width: 4,
                        height: 3,
                        bytes: 9,
                    }),
                    ..p("cat", "")
                },
            ],
            removals: vec![],
        });
        let ex = extract_thread(&t, "videogames", &st).unwrap();
        let docs: Vec<(&str, &str)> = ex
            .docs
            .iter()
            .map(|d| (d.title.as_str(), d.text.as_str()))
            .collect();
        assert_eq!(
            docs,
            [
                ("Anonymous in /videogames/", "I think it is Tetris."),
                ("ann in /videogames/", "Doom"),
                ("cat in /videogames/", "")
            ]
        );
        assert_eq!(ex.docs[2].preview, Some(blob_id(&[7; 32])));
        assert!(ex.discovered.iter().any(|d| d.id == blob_id(&[8; 32])));
        assert_eq!(ex.docs[0].link, thread_link("videogames", &t));
        assert!(extract_thread(&t, CHAT, &st).unwrap().docs.is_empty());
    }
}

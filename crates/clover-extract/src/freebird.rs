//! Freebird (<https://github.com/skandragon/freenet-freebird>, AGPL-3.0): microblogging on Freenet.
//!
//! Three contract kinds matter for search: the global **directory** (listed authors), one **feed**
//! per author (profile, follows, peeps) and one **inbox** per author (pointers to replies other
//! authors posted in their own feeds). Only feeds carry docs; the directory and inboxes discover
//! authors, whose feed and inbox ids are derived the way Freebird's `ui/src/keys.rs` does:
//! `BLAKE3(BLAKE3(wasm) ‖ cbor(params))`.
//!
//! Freebird reads two generations of each contract (its "dual-read window",
//! `kb/specs/dual-read-window.md`): [`Generation::Current`] is the source tree's build
//! (`ui/contracts/<role>.wasm`) and [`Generation::Live`] the build serving users, named in
//! `scripts/live-build.txt` (`d873a2a`) and vendored as `ui/contracts/<role>_v1.wasm`. Both are
//! vendored under `vendor/freebird/`, copied from Freebird commit `03e8157`, and are the source of
//! every code hash and address here.
//!
//! The wire types below are trimmed copies of Freebird's (© Michael Graff, AGPL-3.0), keeping only
//! the fields we read; serde ignores the rest. Sources: `common/src/types.rs` and
//! `common/src/feed.rs` (feed, both generations: `FeedStateV1` and `feed::legacy::LegacyFeedState`
//! share these fields), `contracts/directory-contract/src/lib.rs` (`DirectoryStateV4`),
//! `contracts/inbox-contract/src/state.rs` (`InboxStateV3`) and `ui/src/legacy.rs` (the live
//! directory and inbox, which exist only in Freebird's UI crate).
//!
//! Peeps and profiles are indexed only if their signature verifies under the generation's scheme:
//! domain-tagged payloads (current) or bare CBOR of the record (live). Follows, listings and reply
//! pointers are not verified: they only lead to more GETs, and the feeds they lead to are verified.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use anyhow::{Context, bail};
use ciborium::Value;
use ed25519_dalek::{Signature, VerifyingKey};
use freenet_stdlib::prelude::{ContractKey, Parameters};
use serde::{Deserialize, Serialize};

use super::links::LinkSet;
use super::{AuthorName, Discovered, Doc, DocKind, Extracted};

/// The Freebird web app; peeps and profiles link into it.
pub const WEBAPP_ID: &str = "8nXH9SDHE28yPVbudRJDnf3mJi1AFZeV9EYGsqeya1Nv";

/// Ghost Key master verifying key (`ghostkey_lib::FREENET_MASTER_VERIFYING_KEY_BASE64`, which is
/// the CBOR byte string of these 32 bytes). Part of every feed, inbox and directory parameter set.
const GHOSTKEY_MASTER: [u8; 32] = [
    0x62, 0x9d, 0x97, 0xa2, 0xdd, 0x89, 0x22, 0xf5, 0xec, 0xf1, 0x28, 0xf3, 0x4b, 0xa0, 0x26, 0xab,
    0xfe, 0x6e, 0x85, 0xdd, 0x0f, 0x27, 0x9d, 0x2a, 0xd6, 0x0d, 0xa4, 0x52, 0xc4, 0xb2, 0xfa, 0x73,
];

/// Directory parameter seeds: `directory_contract::DIRECTORY_SEED` and the live build's
/// `ui/src/legacy.rs` `LEGACY_DIRECTORY_SEED`.
const DIRECTORY_SEED_CURRENT: &str = "freebird-directory-v3";
const DIRECTORY_SEED_LIVE: &str = "freebird-directory-v2";

const POST_SIGN_DOMAIN: &[u8] = b"freebird-post-v1";
const PROFILE_SIGN_DOMAIN: &[u8] = b"freebird-profile-v1";

/// An author's posting key (ed25519 verifying key bytes).
pub type Author = [u8; 32];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Generation {
    /// The source tree's build (`ui/contracts/<role>.wasm`).
    Current,
    /// The build serving users (`scripts/live-build.txt`, `ui/contracts/<role>_v1.wasm`).
    Live,
}

pub const GENERATIONS: [Generation; 2] = [Generation::Current, Generation::Live];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FreebirdKind {
    Directory(Generation),
    Feed(Generation),
    Inbox(Generation),
}

// ---- vendored wasm and code hashes ----

/// Base58 code hash of each kind's vendored wasm (`vendor/freebird/` in clover-crawl,
/// whose tests check these against the files).
const CODE_HASHES: [(FreebirdKind, &str); 6] = [
    (
        FreebirdKind::Directory(Generation::Current),
        "DxKzawHhGhVk7FQ1RSBfV7ULDq16tjUmx11v1qPbVkXi",
    ),
    (
        FreebirdKind::Directory(Generation::Live),
        "HvPCKbiSqarQVz7Cqp3tcpvM6jSMzCx23uyFMcyiL2jg",
    ),
    (
        FreebirdKind::Feed(Generation::Current),
        "FPjfoA6JjkohD5ex3e9S3EjqknxcCtUNQpunafXvbSrf",
    ),
    (
        FreebirdKind::Feed(Generation::Live),
        "GiG6E8rdKquVtzrLsXCXPvHHr8axkK4L3ysKjRENCiac",
    ),
    (
        FreebirdKind::Inbox(Generation::Current),
        "HpXQvP2ihwNG6UwbaZ6z7tSAf8hzGtRxXFDbiET1oV4H",
    ),
    (
        FreebirdKind::Inbox(Generation::Live),
        "CmxnHbTtr9FP7QmEtGDRWxWvVTWWmYhBsGGN49RbHmkm",
    ),
];

fn code_hash(kind: FreebirdKind) -> &'static str {
    CODE_HASHES
        .iter()
        .find(|(k, _)| *k == kind)
        .expect("every kind has a code hash")
        .1
}

/// Base58 Freenet code hash of every Freebird contract kind we read.
pub fn code_hashes() -> Vec<(FreebirdKind, String)> {
    CODE_HASHES
        .iter()
        .map(|&(k, h)| (k, h.to_owned()))
        .collect()
}

/// The Freebird contract kind with this base58 code hash, if any.
pub fn kind_of(code_hash: &str) -> Option<FreebirdKind> {
    CODE_HASHES
        .iter()
        .find(|(_, h)| *h == code_hash)
        .map(|(k, _)| *k)
}

// ---- addresses ----

fn instance_id(kind: FreebirdKind, params: &Value) -> String {
    let mut bytes = Vec::new();
    ciborium::into_writer(params, &mut bytes).expect("CBOR into a Vec cannot fail");
    ContractKey::from_params(code_hash(kind), Parameters::from(bytes))
        .expect("code hash constant is base58")
        .encoded_contract_id()
}

/// CBOR of a two-field params struct whose second field is the Ghost Key master, matching
/// serde's encoding of `FeedParametersV1`, `InboxParametersV3` and `LegacyInboxParameters`
/// (an ed25519 `VerifyingKey` serializes as a byte string).
fn key_params(field: &str, key: &Author) -> Value {
    Value::Map(vec![
        (Value::Text(field.into()), Value::Bytes(key.to_vec())),
        (
            Value::Text("ghostkey_master".into()),
            Value::Bytes(GHOSTKEY_MASTER.to_vec()),
        ),
    ])
}

/// The author's feed id per generation, in [`GENERATIONS`] order.
pub fn feed_ids(author: &Author) -> Vec<String> {
    GENERATIONS
        .iter()
        .map(|&g| instance_id(FreebirdKind::Feed(g), &key_params("author", author)))
        .collect()
}

/// The author's inbox id per generation, in [`GENERATIONS`] order.
pub fn inbox_ids(author: &Author) -> Vec<String> {
    GENERATIONS
        .iter()
        .map(|&g| instance_id(FreebirdKind::Inbox(g), &key_params("owner", author)))
        .collect()
}

/// The global directory's id per generation, in [`GENERATIONS`] order.
pub fn directory_ids() -> Vec<String> {
    GENERATIONS
        .iter()
        .map(|&g| {
            let seed = match g {
                Generation::Current => DIRECTORY_SEED_CURRENT,
                Generation::Live => DIRECTORY_SEED_LIVE,
            };
            let params = Value::Map(vec![
                (Value::Text("seed".into()), Value::Text(seed.into())),
                (
                    Value::Text("ghostkey_master".into()),
                    Value::Bytes(GHOSTKEY_MASTER.to_vec()),
                ),
            ]);
            instance_id(FreebirdKind::Directory(g), &params)
        })
        .collect()
}

/// The author key in a feed's or inbox's parameters (both generations), for contracts reached
/// without knowing their author, e.g. by code hash.
pub fn author_from_params(params: &[u8]) -> anyhow::Result<Author> {
    #[derive(Deserialize)]
    struct P {
        #[serde(alias = "owner")]
        author: VerifyingKey,
        #[allow(dead_code)]
        ghostkey_master: VerifyingKey,
    }
    let p: P = ciborium::from_reader(params).context("decoding Freebird feed/inbox parameters")?;
    Ok(p.author.to_bytes())
}

// ---- wire types (trimmed from Freebird, AGPL-3.0) ----

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
struct PostId([u8; 16]);

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
struct PostRef {
    author: Author,
    post: PostId,
}

/// Every field is kept: the live generation signs the CBOR of the whole record.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
struct PostV1 {
    id: PostId,
    time: u64,
    content: String,
    in_reply_to: Option<PostRef>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
struct AuthorizedPost {
    post: PostV1,
    signature: Signature,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
struct ProfileV1 {
    name: String,
    bio: String,
    version: u32,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
struct AuthorizedProfile {
    profile: ProfileV1,
    signature: Signature,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
struct FollowsV1 {
    follows: BTreeSet<Author>,
    version: u32,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
struct AuthorizedFollows {
    follows: FollowsV1,
    signature: Signature,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
struct Posts {
    posts: Vec<AuthorizedPost>,
}

/// `FeedStateV1` / `LegacyFeedState` without the attestation slot.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
struct FeedState {
    profile: AuthorizedProfile,
    follows: AuthorizedFollows,
    posts: Posts,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
struct Listing {
    author: Author,
    last_active: u64,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
struct AuthorizedListing {
    listing: Listing,
}

/// `DirectoryStateV4` (`attested` + `anon`) or the live `LegacyDirectoryState` (`listings`).
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug, Default)]
struct DirectoryState {
    #[serde(skip_serializing_if = "Option::is_none")]
    attested: Option<BTreeMap<Author, AuthorizedListing>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    anon: Option<BTreeMap<Author, AuthorizedListing>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    listings: Option<BTreeMap<Author, AuthorizedListing>>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
struct ReplyPointer {
    replier: Author,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
struct AuthorizedReplyPointer {
    ptr: ReplyPointer,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
struct Pointers {
    pointers: Vec<AuthorizedReplyPointer>,
}

/// `InboxStateV3` / the live `LegacyInboxState`: both hold `pointers.pointers[].ptr.replier`.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
struct InboxState {
    pointers: Pointers,
}

// ---- signatures (Freebird's `check_post` / `check_profile`, per generation) ----

fn post_id(author: &Author, p: &PostV1) -> PostId {
    let mut h = blake3::Hasher::new();
    h.update(author);
    h.update(&p.time.to_be_bytes());
    h.update(p.content.as_bytes());
    if let Some(r) = &p.in_reply_to {
        h.update(&r.author);
        h.update(&r.post.0);
    }
    PostId(h.finalize().as_bytes()[..16].try_into().unwrap())
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn cbor<T: Serialize>(v: &T) -> Vec<u8> {
    let mut out = Vec::new();
    ciborium::into_writer(v, &mut out).expect("CBOR into a Vec cannot fail");
    out
}

fn post_payload(g: Generation, p: &PostV1) -> Vec<u8> {
    match g {
        Generation::Live => cbor(p),
        Generation::Current => {
            let mut out = POST_SIGN_DOMAIN.to_vec();
            out.extend_from_slice(&p.id.0);
            out.extend_from_slice(&p.time.to_le_bytes());
            put_bytes(&mut out, p.content.as_bytes());
            match &p.in_reply_to {
                None => out.push(0),
                Some(r) => {
                    out.push(1);
                    out.extend_from_slice(&r.author);
                    out.extend_from_slice(&r.post.0);
                }
            }
            out
        }
    }
}

fn profile_payload(g: Generation, p: &ProfileV1) -> Vec<u8> {
    match g {
        Generation::Live => cbor(p),
        Generation::Current => {
            let mut out = PROFILE_SIGN_DOMAIN.to_vec();
            out.extend_from_slice(&p.version.to_le_bytes());
            put_bytes(&mut out, p.name.as_bytes());
            put_bytes(&mut out, p.bio.as_bytes());
            out
        }
    }
}

fn post_ok(g: Generation, vk: &VerifyingKey, p: &AuthorizedPost) -> bool {
    p.post.id == post_id(vk.as_bytes(), &p.post)
        && vk
            .verify_strict(&post_payload(g, &p.post), &p.signature)
            .is_ok()
}

fn profile_ok(g: Generation, vk: &VerifyingKey, p: &AuthorizedProfile) -> bool {
    vk.verify_strict(&profile_payload(g, &p.profile), &p.signature)
        .is_ok()
}

// ---- links ----

fn b58(bytes: &[u8]) -> String {
    bs58::encode(bytes).into_string()
}

/// The web app's author view (`View::Author`, `#/author/<author b58>`).
pub fn profile_link(author: &Author) -> String {
    format!("freenet:{WEBAPP_ID}/#/author/{}", b58(author))
}

/// The web app's thread view of one peep (`View::Thread`, `#/thread/<author b58>/<post b58>`).
pub fn peep_link(author: &Author, post_id: &[u8; 16]) -> String {
    format!(
        "freenet:{WEBAPP_ID}/#/thread/{}/{}",
        b58(author),
        b58(post_id)
    )
}

/// Profile bio opt-out marker (ASCII case-insensitive).
fn opted_out(bio: &str) -> bool {
    bio.to_ascii_lowercase().contains("#noindex")
}

// ---- extractors ----

/// Adds derived ids (confirmed links) after the scanned ones, skipping duplicates and `own_id`.
fn add_ids(out: &mut Extracted, own_id: &str, ids: impl IntoIterator<Item = String>) {
    let mut seen: HashSet<String> = out.discovered.iter().map(|d| d.id.clone()).collect();
    seen.insert(own_id.to_owned());
    for id in ids {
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

fn feed_and_inbox_ids(authors: &[Author]) -> Vec<String> {
    authors
        .iter()
        .flat_map(|a| feed_ids(a).into_iter().chain(inbox_ids(a)))
        .collect()
}

/// Directory state (either generation) → every listed author's feed and inbox ids, all
/// generations. Also returns the listed authors, so the caller can tell each derived feed's author
/// to [`extract_feed`].
pub fn extract_directory(state: &[u8]) -> anyhow::Result<(Extracted, Vec<Author>)> {
    let s: DirectoryState =
        ciborium::from_reader(state).context("decoding Freebird directory state")?;
    let listings: Vec<&AuthorizedListing> = match (&s.attested, &s.anon, &s.listings) {
        (Some(attested), Some(anon), None) => attested.values().chain(anon.values()).collect(),
        (None, None, Some(listings)) => listings.values().collect(),
        _ => bail!(
            "Freebird directory state has neither the current (attested/anon) nor the live (listings) layout"
        ),
    };
    let authors: Vec<Author> = listings
        .iter()
        .map(|l| l.listing.author)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut out = Extracted::default();
    add_ids(&mut out, "", feed_and_inbox_ids(&authors));
    Ok((out, authors))
}

/// Inbox state (either generation) → each replier's feed ids, all generations. Also returns the
/// repliers.
pub fn extract_inbox(state: &[u8]) -> anyhow::Result<(Extracted, Vec<Author>)> {
    let s: InboxState = ciborium::from_reader(state).context("decoding Freebird inbox state")?;
    let authors: Vec<Author> = s
        .pointers
        .pointers
        .iter()
        .map(|p| p.ptr.replier)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut out = Extracted::default();
    add_ids(&mut out, "", authors.iter().flat_map(feed_ids));
    Ok((out, authors))
}

/// Feed state of `author` at `feed_id` → one doc per peep and one for the profile.
///
/// `feed_id` must be one of `author`'s [`feed_ids`]; its generation picks the signature scheme.
/// Peeps (and the profile) whose signature does not verify are dropped. `#noindex` in the bio
/// marks every doc noindex. Followed authors give feed and inbox ids, replied-to authors feed ids,
/// and peep text and the bio are scanned for links. Also returns the followed and replied-to
/// authors.
pub fn extract_feed(
    feed_id: &str,
    author: &Author,
    state: &[u8],
) -> anyhow::Result<(Extracted, Vec<Author>)> {
    let generation = feed_ids(author)
        .iter()
        .position(|id| id == feed_id)
        .map(|i| GENERATIONS[i])
        .with_context(|| {
            format!(
                "{feed_id} is not the Freebird feed of author {}",
                b58(author)
            )
        })?;
    let vk =
        VerifyingKey::from_bytes(author).context("Freebird author key is not an ed25519 key")?;
    let s: FeedState = ciborium::from_reader(state).context("decoding Freebird feed state")?;

    let profile = profile_ok(generation, &vk, &s.profile).then_some(&s.profile.profile);
    if profile.is_none() {
        tracing::warn!(
            feed_id,
            "Freebird profile signature invalid; profile ignored"
        );
    }
    let noindex = profile.is_some_and(|p| opted_out(&p.bio));
    let display = profile
        .map(|p| p.name.trim())
        .filter(|n| !n.is_empty())
        .map_or_else(|| b58(author), str::to_owned);

    let mut links = LinkSet::new(feed_id);
    let mut docs = Vec::new();
    if let Some(p) = profile {
        links.scan(p.bio.as_bytes());
        docs.push(Doc {
            item_key: "profile".into(),
            kind: DocKind::Profile,
            title: display.clone(),
            text: p.bio.clone(),
            link: profile_link(author),
            author: Some(b58(author)),
            ts: None,
            noindex,
            nsfw: false,
            preview: None,
            media: None,
            reply_to: None,
            repost_of: None,
            attachments: Vec::new(),
        });
    }

    let mut replied = BTreeSet::new();
    let mut bad = 0usize;
    for p in &s.posts.posts {
        if !post_ok(generation, &vk, p) {
            bad += 1;
            continue;
        }
        let post = &p.post;
        links.scan(post.content.as_bytes());
        if let Some(r) = &post.in_reply_to {
            replied.insert(r.author);
        }
        docs.push(Doc {
            item_key: hex::encode(post.id.0),
            kind: DocKind::Peep,
            title: display.clone(),
            text: post.content.clone(),
            link: peep_link(author, &post.id.0),
            author: Some(display.clone()),
            ts: Some(post.time),
            noindex,
            nsfw: false,
            preview: None,
            media: None,
            reply_to: None,
            repost_of: None,
            attachments: Vec::new(),
        });
    }
    if bad > 0 {
        tracing::warn!(
            feed_id,
            bad,
            total = s.posts.posts.len(),
            "Freebird peeps with invalid signatures dropped"
        );
    }

    let follows: Vec<Author> = s.follows.follows.follows.iter().copied().collect();
    replied.remove(author);
    let mut out = Extracted {
        docs,
        ..links.into_extracted()
    };
    if !noindex {
        out.names
            .extend(profile.and_then(|p| AuthorName::of(&b58(author), &p.name)));
    }
    add_ids(&mut out, feed_id, feed_and_inbox_ids(&follows));
    add_ids(&mut out, feed_id, replied.iter().flat_map(feed_ids));
    let mut authors: BTreeSet<Author> = follows.into_iter().collect();
    authors.extend(replied);
    Ok((out, authors.into_iter().collect()))
}

#[cfg(any(test, feature = "test-util"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
pub mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use freenet_stdlib::prelude::ContractCode;
    use sha2::{Digest, Sha256};

    pub fn sk(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    pub fn vk(seed: u8) -> Author {
        sk(seed).verifying_key().to_bytes()
    }

    /// For the crawler's tests: a validly signed feed state of author `seed` under `g`, with
    /// one peep per text.
    pub fn feed_state(g: Generation, seed: u8, peeps: &[&str]) -> Vec<u8> {
        let k = sk(seed);
        let posts = peeps
            .iter()
            .enumerate()
            .map(|(i, text)| post(g, &k, 1_700_000_000_000 + i as u64, text, None))
            .collect();
        feed(g, &k, "", &[], posts)
    }

    /// For the crawler's tests: a feed's parameters, as the node returns them.
    pub fn feed_params(author: &Author) -> Vec<u8> {
        cbor(&key_params("author", author))
    }

    fn wasm(kind: FreebirdKind) -> &'static [u8] {
        use FreebirdKind::*;
        use Generation::*;
        match kind {
            Directory(Current) => include_bytes!("../vendor/freebird/directory_contract.wasm"),
            Directory(Live) => include_bytes!("../vendor/freebird/directory_contract_v1.wasm"),
            Feed(Current) => include_bytes!("../vendor/freebird/feed_contract.wasm"),
            Feed(Live) => include_bytes!("../vendor/freebird/feed_contract_v1.wasm"),
            Inbox(Current) => include_bytes!("../vendor/freebird/inbox_contract.wasm"),
            Inbox(Live) => include_bytes!("../vendor/freebird/inbox_contract_v1.wasm"),
        }
    }

    fn ids(out: &Extracted) -> Vec<&str> {
        out.discovered.iter().map(|d| d.id.as_str()).collect()
    }

    /// The vendored wasm is byte-identical to Freebird's pinned `scripts/wasm-hashes.txt`.
    #[test]
    fn freebird_vendored_wasm_matches_pins() {
        use FreebirdKind::*;
        use Generation::*;
        let pins = [
            (
                Directory(Current),
                "60c17f8627e5021b6e709cdaf4ef3d249243ba136decc1264190c4f84cbaa21b",
            ),
            (
                Directory(Live),
                "c44e9c12c08ef63220925864d2314852adeee6906636dfabc876d83adfb4017f",
            ),
            (
                Feed(Current),
                "c59f2fd487d0a748db20c1a721dca27144541fda2acf750f7856395be1c21aac",
            ),
            (
                Feed(Live),
                "8e46b46c28b11681b4616ad6542acebcf5d5ce3cfc937290b751242703df03f0",
            ),
            (
                Inbox(Current),
                "307b9029cf64fda516fa94f40b6c96a40dd1139d72895a9b7efa91a5adc064ab",
            ),
            (
                Inbox(Live),
                "1534caa1e88b17ba3fda4c39e41616b24c2cbed9493867f26bd3c564e7b0a22f",
            ),
        ];
        for (kind, sha) in pins {
            let wasm = wasm(kind);
            assert_eq!(hex::encode(Sha256::digest(wasm)), sha, "{kind:?}");
            let hash = ContractCode::from(wasm.to_vec()).hash_str();
            assert_eq!(hash, code_hash(kind), "{kind:?}");
        }
        for (kind, hash) in code_hashes() {
            assert_eq!(kind_of(&hash), Some(kind));
        }
        assert_eq!(kind_of("11111111111111111111111111111111"), None);
    }

    /// Freebird `ui/src/keys.rs` `golden_addresses_pinned` (directory, feed and inbox rows).
    #[test]
    fn freebird_golden_addresses() {
        let author = vk(7);
        assert_eq!(
            directory_ids(),
            [
                "9fGcxYMNAdMET8h9mBsBobCHqHKV2YzxCfAN68rB8JBQ",
                "Lci4MiN15tQ41PKqkzbj2mi9qXMuphQG8vU4tqt5CJG"
            ]
        );
        assert_eq!(
            feed_ids(&author),
            [
                "8iQ3nkukYF4Ux7Cixrtm8CBwc9J7ZZRZCxawxo14gatV",
                "8Drbx64Ahoc6o6MkBZQ15xGBaDCiNLT9t2TXJf6sSR5Q"
            ]
        );
        assert_eq!(
            inbox_ids(&author),
            [
                "6rqG9SwSeXdG7BagLgoEFLZ2A7UVwsMA3yxcYgsVrsv3",
                "sCJ9HQJGnHE1NGEWEC73CpWBPymT2ievqDW4iXh7Pgb"
            ]
        );
    }

    #[test]
    fn freebird_author_from_params() {
        let params = cbor(&key_params("author", &vk(7)));
        assert_eq!(author_from_params(&params).unwrap(), vk(7));
        let params = cbor(&key_params("owner", &vk(8)));
        assert_eq!(author_from_params(&params).unwrap(), vk(8));
        assert!(author_from_params(b"\xa0").is_err());
    }

    /// Bytes the deployed live directory contract wrote (Freebird `ui/fixtures/directory_legacy.cbor`):
    /// authors are `SigningKey::from_bytes(&[seed; 32])` for seeds 11, 12, 13.
    #[test]
    fn freebird_live_directory_fixture() {
        let state = include_bytes!("../vendor/freebird/directory_legacy.cbor");
        let (out, authors) = extract_directory(state).unwrap();
        let mut want = vec![vk(11), vk(12), vk(13)];
        want.sort();
        assert_eq!(authors, want);
        let mut want_ids: Vec<String> = Vec::new();
        for a in &want {
            want_ids.extend(feed_ids(a).into_iter().chain(inbox_ids(a)));
        }
        assert_eq!(
            ids(&out),
            want_ids.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert!(out.discovered.iter().all(|d| !d.candidate));
        assert!(out.docs.is_empty());
    }

    #[test]
    fn freebird_current_directory() {
        let l = |seed| AuthorizedListing {
            listing: Listing {
                author: vk(seed),
                last_active: 5,
            },
        };
        let state = DirectoryState {
            attested: Some([(vk(1), l(1))].into()),
            anon: Some([(vk(2), l(2)), (vk(1), l(1))].into()),
            listings: None,
        };
        let (out, authors) = extract_directory(&cbor(&state)).unwrap();
        let mut want = vec![vk(1), vk(2)];
        want.sort();
        assert_eq!(authors, want);
        assert_eq!(out.discovered.len(), 8);

        assert!(extract_directory(&cbor(&DirectoryState::default())).is_err());
        assert!(extract_directory(b"not cbor").is_err());
    }

    /// Freebird `ui/src/legacy.rs` `legacy_state_wire_format_kat` inbox bytes (replier = seed 3).
    #[test]
    fn freebird_live_inbox_kat() {
        let state = hex::decode(
            "a2656372656473a1656372656473a1982018ed1849182818c6182818d118c218c618ea18e9\
             0318381890185918951861182918591827183a185c186318f91836183618c118461418ac18\
             87183718d1a26b706f7374696e675f6b65795820ed4928c628d1c2c6eae903389059956129\
             59273a5c63f93636c14614ac8737d16b6174746573746174696f6ef668706f696e74657273\
             a168706f696e7465727381a263707472a5677265706c696572982018ed1849182818c61828\
             18d118c218c618ea18e90318381890185918951861182918591827183a185c186318f91836\
             183618c118461418ac1887183718d16b66696e6765727072696e7469616e6f6e3a74657374\
             6b7461726765745f706f737490111111111111111111111111111111116a7265706c795f70\
             6f737490182218221822182218221822182218221822182218221822182218221822182264\
             74696d651b0102030405060708697369676e6174757265984018ef18f418501871181f1880\
             1889189718a20a18b713186118190318ae18bc183418ce188118d3185818ce18ff186118fa\
             189618d418a918e918551869187a184318aa188718381879187b18a3189018ca18b118bb09\
             18811826188118ab18b0184818b1184b04051845185018a418fb18981835170c06"
                .replace([' ', '\n'], ""),
        )
        .unwrap();
        let (out, authors) = extract_inbox(&state).unwrap();
        assert_eq!(authors, [vk(3)]);
        assert_eq!(ids(&out), feed_ids(&vk(3)));
        assert!(extract_inbox(b"\xa0").is_err());
    }

    fn post(
        g: Generation,
        k: &SigningKey,
        time: u64,
        content: &str,
        reply: Option<PostRef>,
    ) -> AuthorizedPost {
        let a = k.verifying_key().to_bytes();
        let mut post = PostV1 {
            id: PostId([0; 16]),
            time,
            content: content.into(),
            in_reply_to: reply,
        };
        post.id = post_id(&a, &post);
        AuthorizedPost {
            signature: k.sign(&post_payload(g, &post)),
            post,
        }
    }

    fn feed(
        g: Generation,
        k: &SigningKey,
        bio: &str,
        follows: &[Author],
        posts: Vec<AuthorizedPost>,
    ) -> Vec<u8> {
        let profile = ProfileV1 {
            name: "Ada".into(),
            bio: bio.into(),
            version: 1,
        };
        let follows = FollowsV1 {
            follows: follows.iter().copied().collect(),
            version: 1,
        };
        cbor(&FeedState {
            profile: AuthorizedProfile {
                signature: k.sign(&profile_payload(g, &profile)),
                profile,
            },
            // Follows signatures are not checked; any signature will do.
            follows: AuthorizedFollows {
                signature: k.sign(b"follows"),
                follows,
            },
            posts: Posts { posts },
        })
    }

    #[test]
    fn freebird_feed_docs_and_links() {
        let k = sk(7);
        let a = vk(7);
        let other = "E4m5WbaC4cdbpDjL82WfYUnrM9iMnfaaN8Tsn7UHPMjZ";
        for (i, g) in GENERATIONS.into_iter().enumerate() {
            let reply = PostRef {
                author: vk(9),
                post: PostId([1; 16]),
            };
            let good = post(
                g,
                &k,
                1_700_000_000_000,
                &format!("see freenet:{other} https://github.com/a/b"),
                None,
            );
            let replying = post(g, &k, 1_700_000_001_000, "agreed", Some(reply));
            let mut forged = post(g, &k, 1_700_000_002_000, "real", None);
            forged.post.content = "forged".into();
            // Signed under the other generation's scheme.
            let wrong_scheme = post(
                GENERATIONS[1 - i],
                &k,
                1_700_000_003_000,
                "other scheme",
                None,
            );
            let state = feed(
                g,
                &k,
                "hello",
                &[vk(8)],
                vec![good.clone(), replying.clone(), forged, wrong_scheme],
            );
            let feed_id = &feed_ids(&a)[i];

            let (out, authors) = extract_feed(feed_id, &a, &state).unwrap();
            assert_eq!(authors, [vk(8), vk(9)]);
            assert_eq!(
                out.names,
                AuthorName::of(&b58(&a), "Ada")
                    .into_iter()
                    .collect::<Vec<_>>()
            );
            let kinds: Vec<_> = out.docs.iter().map(|d| (d.kind, d.text.as_str())).collect();
            assert_eq!(
                kinds,
                [
                    (DocKind::Profile, "hello"),
                    (DocKind::Peep, good.post.content.as_str()),
                    (DocKind::Peep, "agreed"),
                ],
                "{g:?}"
            );
            let peep = &out.docs[1];
            assert_eq!(peep.item_key, hex::encode(good.post.id.0));
            assert_eq!(peep.title, "Ada");
            assert_eq!(peep.author.as_deref(), Some("Ada"));
            assert_eq!(peep.ts, Some(1_700_000_000_000));
            assert_eq!(
                peep.link,
                format!(
                    "freenet:{WEBAPP_ID}/#/thread/{}/{}",
                    b58(&a),
                    b58(&good.post.id.0)
                )
            );
            assert_eq!(
                out.docs[0].link,
                format!("freenet:{WEBAPP_ID}/#/author/{}", b58(&a))
            );
            assert!(out.docs.iter().all(|d| !d.noindex));

            let mut want = vec![other.to_owned()];
            want.extend(feed_ids(&vk(8)).into_iter().chain(inbox_ids(&vk(8))));
            want.extend(feed_ids(&vk(9)));
            assert_eq!(
                ids(&out),
                want.iter().map(String::as_str).collect::<Vec<_>>()
            );
            assert!(out.discovered.iter().all(|d| !d.candidate));
            assert_eq!(out.code_links, ["https://github.com/a/b"]);
        }
    }

    #[test]
    fn freebird_feed_noindex_and_checks() {
        let k = sk(7);
        let a = vk(7);
        let g = Generation::Live;
        let state = feed(
            g,
            &k,
            "quiet please #NoIndex",
            &[],
            vec![post(g, &k, 5, "hi", None)],
        );
        let (out, _) = extract_feed(&feed_ids(&a)[1], &a, &state).unwrap();
        assert_eq!(out.docs.len(), 2);
        assert!(out.docs.iter().all(|d| d.noindex));
        assert!(out.names.is_empty(), "an opted-out author's name stays out");

        // A profile signed under the wrong scheme is ignored: the key stands in for the name.
        let state = feed(
            Generation::Current,
            &k,
            "",
            &[],
            vec![post(g, &k, 5, "hi", None)],
        );
        let (out, _) = extract_feed(&feed_ids(&a)[1], &a, &state).unwrap();
        assert_eq!(out.docs.len(), 1);
        assert_eq!(out.docs[0].author, Some(b58(&a)));
        assert!(out.names.is_empty(), "no verified profile, no name");

        // The feed id must belong to the author.
        assert!(extract_feed(&feed_ids(&vk(8))[0], &a, &state).is_err());
        assert!(extract_feed(&feed_ids(&a)[0], &a, b"\xa0").is_err());
    }

    /// Reads the live network through the local node (≤ 10 GETs).
    #[cfg(test)]
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs a local Freenet node"]
    async fn freebird_live_network() {
        use clover_crawl::node::{DEFAULT_URL, Node};
        let node = Node::new(DEFAULT_URL, 2, std::time::Duration::from_secs(60));
        let mut authors = Vec::new();
        for (g, id) in GENERATIONS.iter().zip(directory_ids()) {
            match node.get(&id, true).await {
                Ok(Some(f)) => {
                    let kind = kind_of(f.code.as_ref().map(|c| c.hash.as_str()).unwrap());
                    let (_, listed) = extract_directory(&f.state).unwrap();
                    println!(
                        "directory {g:?} {id}: {kind:?}, {} bytes, {} authors",
                        f.state.len(),
                        listed.len()
                    );
                    if authors.is_empty() {
                        authors = listed;
                    }
                }
                other => println!("directory {g:?} {id}: {other:?}"),
            }
        }
        let mut gets = 2;
        let mut feeds = 0;
        for a in &authors {
            for (g, id) in GENERATIONS.iter().zip(feed_ids(a)) {
                if gets == 10 || feeds == 3 {
                    return;
                }
                gets += 1;
                match node.get(&id, true).await {
                    Ok(Some(f)) => {
                        feeds += 1;
                        let kind = kind_of(f.code.as_ref().map(|c| c.hash.as_str()).unwrap());
                        let (out, follows) = extract_feed(&id, a, &f.state).unwrap();
                        let peeps = out.docs.iter().filter(|d| d.kind == DocKind::Peep).count();
                        let stored = ciborium::from_reader::<FeedState, _>(&f.state[..])
                            .unwrap()
                            .posts
                            .posts
                            .len();
                        let profile = out.docs.iter().find(|d| d.kind == DocKind::Profile);
                        println!(
                            "feed {g:?} {id}: {kind:?}, {peeps}/{stored} peeps verified, profile {:?}, {} follows/replied, {} discovered",
                            profile.map(|p| &p.title),
                            follows.len(),
                            out.discovered.len()
                        );
                    }
                    other => println!(
                        "feed {g:?} {id}: {:?}",
                        other.map(|o| o.map(|f| f.state.len()))
                    ),
                }
            }
        }
    }
}

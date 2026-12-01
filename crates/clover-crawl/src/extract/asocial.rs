//! asocial (<https://gitlab.com/porky11/asocial>, MIT OR Apache-2.0): small games, pages,
//! pictures, sounds, videos and links on Freenet, with profiles, comments and playlists.
//!
//! asocial has three pieces of frozen contract code (`docs/architecture.md`): the **site**
//! contract (one work, a person's pictures, or the portal; its state is the web container
//! layout, so sites go through the website extractor), the **records** contract (every catalog,
//! discussion, profile and playlist: an author's signed records in the slots of a named store),
//! and the identity delegate (not a contract). This module reads the records contract. Every
//! instance shares one code hash, from the vendored `vendor/asocial/asocial_records_contract.wasm`
//! (asocial `contracts/`, commit `44b6b92`); which store an instance is comes from its
//! parameters (`StoreParameters`: an optional owner, proof-of-work rules, a cap, the name), which
//! the node returns with the code and the crawler keeps (`docs/record-formats.md`, "Stores and
//! slots"):
//!
//! | Store (name) | Owner | Docs | Leads to |
//! |---|---|---|---|
//! | `directory\0<catalog>` | none | none | every pointing publisher |
//! | `works\0<catalog>` | publisher | one `Page` per listed work | the work's sites and discussion, linked works, the publisher |
//! | `own` | person | the profile (`Profile`), each playlist (`Page`) | trusted and followed people, playlist works |
//! | `discussion\0<subject>` | none | one `Peep` per comment | authors, mentions, quotes, the subject |
//! | `mailbox\0…`, `mailbox-private\0…` | | never read: direct messages and private state | |
//! | anything else (communities, lobbies, handlers) | | none | none |
//!
//! "Leads to" a person means their own store, their page's discussion and their works store in
//! every known catalog ([`CATALOGS`] and the catalog of the store being read).
//!
//! The record formats come from asocial's own crates (pinned by git rev), so parsing, the
//! owner's `hide:` records, deletions (a comment without text, a withdrawn work or playlist) and
//! the store rules are asocial's. Every record is checked as the records contract checks it
//! (signature for its store name, owner, proof of work); records that fail are dropped.
//!
//! Links point into the portal ([`PORTAL_ID`]): `#work/<slot name>`, `#person/<key>`,
//! `#playlist/<owner>/<id>`, `#work/<slot name>/<comment id>` and `#person/<key>/<comment id>`
//! (the portal's `app.rs` `route` and `comment_in_route`).

use std::collections::BTreeSet;
use std::sync::LazyLock;

use anyhow::{Context, bail};
use asocial_catalog::{
    AssetLink, Entry, LINK_SCHEME, SiteCodes, SlotName, Trailer, Visibility, WorkKind, WorkRef,
    Works, directory_parameters, works_parameters,
};
use asocial_identity::PublicKey;
use asocial_playlist::Playlists;
use asocial_profile::{Profile, own_store};
use asocial_records::{Record, Store, StoreParameters};
use asocial_thread::{Subject, Thread, discussion_parameters};
use freenet_stdlib::prelude::{ContractCode, ContractKey, Parameters};

use super::links::LinkSet;
use super::{Discovered, Doc, DocKind, Extracted};

/// The asocial portal: site `asocial portal` of publisher
/// `6e2qtUXtZP1jDPpKKf3ZVNnANdZowJH6UgjtZmsdvLwo` (the live portal's site parameters) under the
/// current site contract; every doc links into it. From asocial's `README.md` ("Getting
/// started"); a test derives it.
pub const PORTAL_ID: &str = "BhhLhAiMAcZaSEJ31Zwri59D3F3E112DY6w3J51iLJT9";

/// Catalog names whose directories are seeded and whose works stores are derived for every
/// person found: the live portal's (its `llms.txt`: "This portal shows the catalog `asocial`").
pub const CATALOGS: &[&str] = &["asocial"];

const DIRECTORY_PREFIX: &[u8] = b"directory\0";
const WORKS_PREFIX: &[u8] = b"works\0";
const DISCUSSION_PREFIX: &[u8] = b"discussion\0";
const OWN_NAME: &[u8] = b"own";
/// Direct messages (`mailbox\0`, sealed) and a person's private state (`mailbox-private\0`).
const PRIVATE_PREFIX: &[u8] = b"mailbox";
const POINTER_SLOT: &[u8] = b"works";

static RECORDS_CODE: LazyLock<ContractCode<'static>> = LazyLock::new(|| {
    ContractCode::from(
        include_bytes!("../../vendor/asocial/asocial_records_contract.wasm").to_vec(),
    )
});

/// Base58 code hash of the records contract.
pub fn records_code_hash() -> String {
    RECORDS_CODE.hash_str()
}

/// Whether contracts with this code hash are asocial record stores.
pub fn is_records(code_hash: &str) -> bool {
    code_hash == RECORDS_CODE.hash_str()
}

// ---- addresses ----

fn store_id(params: &StoreParameters) -> String {
    ContractKey::from_params_and_code(Parameters::from(params.encode()), &*RECORDS_CODE)
        .encoded_contract_id()
}

/// The directory of every catalog in [`CATALOGS`]: the seeds of asocial's people and works.
pub fn directory_ids() -> Vec<String> {
    CATALOGS
        .iter()
        .map(|c| store_id(&directory_parameters(c).expect("catalog names are valid store names")))
        .collect()
}

/// A person's own store, page discussion and works store in each of `catalogs`.
fn person_ids(key: PublicKey, catalogs: &[String]) -> Vec<String> {
    let mut ids = vec![
        store_id(&own_store(key).expect("own store parameters are fixed")),
        store_id(&discussion_parameters(&Subject::person(key)).expect("a key is a subject")),
    ];
    for c in catalogs {
        if let Ok(p) = works_parameters(c, key) {
            ids.push(store_id(&p));
        }
    }
    ids
}

/// A work's discussion, then its publisher (see [`person_ids`]).
fn work_ids(publisher: PublicKey, title: &str, catalogs: &[String]) -> Vec<String> {
    let mut ids = Vec::new();
    if let Some(p) = Subject::work(publisher, title)
        .ok()
        .and_then(|s| discussion_parameters(&s).ok())
    {
        ids.push(store_id(&p));
    }
    ids.extend(person_ids(publisher, catalogs));
    ids
}

fn work_ref_ids(r: &WorkRef, catalogs: &[String]) -> Vec<String> {
    work_ids(r.publisher(), r.title(), catalogs)
}

// ---- links ----

fn portal_link(route: &str) -> String {
    format!("freenet:{PORTAL_ID}/#{route}")
}

/// The portal's short name of a work: the first 16 bytes of BLAKE3 of its slot bytes, which are
/// its discussion subject (`Entry::slot_name`).
fn slot_name(subject: &[u8]) -> SlotName {
    let mut name = [0; 16];
    name.copy_from_slice(&blake3::hash(subject).as_bytes()[..16]);
    SlotName(name)
}

/// `asocial://<publisher>/<work>…` references in free text, and the text with them blanked out
/// (their publisher key would otherwise be scanned as a candidate contract id).
fn asset_links(text: &str) -> (Vec<AssetLink>, String) {
    let mut rest = text.to_owned();
    let links = text
        .match_indices(LINK_SCHEME)
        .filter_map(|(i, _)| {
            let end = text[i..]
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, ',' | ')' | ']' | '>' | '"' | '\'' | '<')
                })
                .map_or(text.len(), |n| i + n);
            let link = text[i..end].parse().ok()?;
            rest.replace_range(i..end, &" ".repeat(end - i));
            Some(link)
        })
        .collect();
    (links, rest)
}

// ---- reading ----

enum StoreKind<'a> {
    Directory(&'a [u8]),
    Works(&'a [u8]),
    Own,
    Discussion(&'a [u8]),
    Private,
    Other,
}

fn kind_of(name: &[u8]) -> StoreKind<'_> {
    if let Some(c) = name.strip_prefix(DIRECTORY_PREFIX) {
        StoreKind::Directory(c)
    } else if let Some(c) = name.strip_prefix(WORKS_PREFIX) {
        StoreKind::Works(c)
    } else if name == OWN_NAME {
        StoreKind::Own
    } else if let Some(s) = name.strip_prefix(DISCUSSION_PREFIX) {
        StoreKind::Discussion(s)
    } else if name.starts_with(PRIVATE_PREFIX) {
        StoreKind::Private
    } else {
        StoreKind::Other
    }
}

/// The records of a state that the store takes (signed by their author for this store, by the
/// owner if it has one, with the proof of work it asks); the others are dropped with a warning.
fn accepted(id: &str, params: &StoreParameters, state: &[u8]) -> anyhow::Result<Vec<Record>> {
    let records =
        Store::read_records(state).map_err(|e| anyhow::anyhow!("decoding asocial records: {e}"))?;
    let total = records.len();
    let ok: Vec<Record> = records
        .into_iter()
        .filter(|r| r.check(params).is_ok())
        .collect();
    if ok.len() < total {
        tracing::warn!(
            id,
            dropped = total - ok.len(),
            total,
            "asocial records failing the store's checks dropped"
        );
    }
    Ok(ok)
}

fn merge_err(e: asocial_records::StoreError) -> anyhow::Error {
    anyhow::anyhow!("merging checked asocial records: {e}")
}

fn store_of(params: &StoreParameters, records: Vec<Record>) -> anyhow::Result<Store> {
    let mut store = Store::new(params.clone());
    store.merge(records).map_err(merge_err)?;
    Ok(store)
}

fn key_b58(k: PublicKey) -> String {
    k.to_string()
}

fn ms(secs: u64) -> u64 {
    secs.saturating_mul(1000)
}

/// Words for a work's kind, as the portal sorts works (`WorkKind`).
fn kind_word(entry: &Entry) -> &'static str {
    match WorkKind::of(entry) {
        WorkKind::Game => "game",
        WorkKind::Tool => "tool",
        WorkKind::Picture => "picture",
        WorkKind::Song => "sound",
        WorkKind::Video => "video",
        WorkKind::Page => "link",
    }
}

struct Out {
    links: LinkSet,
    docs: Vec<Doc>,
    derived: Vec<String>,
}

impl Out {
    fn new(id: &str) -> Self {
        Self {
            links: LinkSet::new(id),
            docs: Vec::new(),
            derived: Vec::new(),
        }
    }

    /// Scan free text for contract links and `asocial://` references.
    fn text(&mut self, text: &str, catalogs: &[String]) {
        let (links, rest) = asset_links(text);
        self.links.scan(rest.as_bytes());
        for link in links {
            let mut catalogs = catalogs.to_vec();
            catalogs.extend(link.catalog().map(str::to_owned));
            self.derived
                .extend(work_ids(link.publisher(), link.work(), &catalogs));
            self.derived.extend(
                link.sites(&SiteCodes::default())
                    .into_iter()
                    .map(|k| bs58::encode(k.0).into_string()),
            );
        }
    }

    /// Derived ids (confirmed) after the scanned ones, skipping duplicates and `own_id`.
    fn finish(self, own_id: &str) -> Extracted {
        let mut out = Extracted {
            docs: self.docs,
            ..self.links.into_extracted()
        };
        let mut seen: BTreeSet<String> = out.discovered.iter().map(|d| d.id.clone()).collect();
        seen.insert(own_id.to_owned());
        for id in self.derived {
            if seen.insert(id.clone()) {
                out.discovered.push(Discovered {
                    id,
                    candidate: false,
                });
            } else if let Some(d) = out.discovered.iter_mut().find(|d| d.id == id) {
                d.candidate = false;
            }
        }
        out
    }
}

/// A records contract instance (`id`, with its stored parameters) → docs and the stores and
/// sites it leads to. Fails without parameters, when they are not this contract's, or when the
/// state does not decode as records.
pub fn extract(id: &str, state: &[u8], params: Option<&[u8]>) -> anyhow::Result<Extracted> {
    let raw = params.with_context(|| {
        format!("asocial store {id} has no stored parameters; its kind is unknown")
    })?;
    let params = StoreParameters::decode(raw)
        .map_err(|e| anyhow::anyhow!("decoding asocial store parameters: {e}"))?;
    if store_id(&params) != id {
        bail!("parameters stored for {id} are not those of this asocial store");
    }
    let mut catalogs: Vec<String> = CATALOGS.iter().map(|c| (*c).to_owned()).collect();
    let mut out = Out::new(id);
    match kind_of(params.name()) {
        StoreKind::Private | StoreKind::Other => return Ok(Extracted::default()),
        StoreKind::Directory(catalog) => {
            push_catalog(&mut catalogs, catalog);
            let store = store_of(&params, accepted(id, &params, state)?)?;
            let publishers: BTreeSet<PublicKey> = store
                .records()
                .filter(|r| r.slot() == POINTER_SLOT)
                .map(Record::author)
                .collect();
            for p in publishers {
                out.derived.extend(person_ids(p, &catalogs));
            }
        }
        StoreKind::Works(catalog) => {
            push_catalog(&mut catalogs, catalog);
            let owner = params
                .owner()
                .context("asocial works store without an owner")?;
            let mut works = Works::new(params.clone());
            works
                .merge(accepted(id, &params, state)?)
                .map_err(merge_err)?;
            out.derived.extend(person_ids(owner, &catalogs));
            for entry in works.entries() {
                work(&mut out, entry, &catalogs);
            }
        }
        StoreKind::Own => {
            let owner = params
                .owner()
                .context("asocial own store without an owner")?;
            let store = store_of(&params, accepted(id, &params, state)?)?;
            own(&mut out, owner, &store, &catalogs);
        }
        StoreKind::Discussion(subject) => {
            let mut thread = Thread::new(params.clone());
            thread
                .merge(accepted(id, &params, state)?)
                .map_err(merge_err)?;
            discussion(&mut out, subject, &thread, &catalogs)?;
        }
    }
    Ok(out.finish(id))
}

fn push_catalog(catalogs: &mut Vec<String>, name: &[u8]) {
    if let Ok(name) = std::str::from_utf8(name)
        && !catalogs.iter().any(|c| c == name)
    {
        catalogs.push(name.to_owned());
    }
}

/// One catalog entry: a `Page` doc unless withdrawn (no doc) or unlisted (noindex), and what it
/// leads to.
fn work(out: &mut Out, entry: &Entry, catalogs: &[String]) {
    let listing = entry.listing();
    for r in [listing.moved_from(), listing.moved_to()]
        .into_iter()
        .flatten()
    {
        out.derived.extend(work_ref_ids(r, catalogs));
    }
    if entry.withdrawn() {
        return;
    }
    let publisher = entry.publisher();
    let unlisted = listing.visibility() == Visibility::Unlisted;
    // An unlisted work is kept off every list: its site and discussion are not followed either,
    // or they would be indexed on their own.
    if !unlisted {
        out.derived
            .extend(work_ids(publisher, listing.title(), catalogs));
        out.derived.extend(
            entry
                .sites(&SiteCodes::default())
                .into_iter()
                .map(|k| bs58::encode(k.0).into_string()),
        );
    }
    for d in listing.downloads() {
        if let Some(r) = d.work() {
            out.derived.extend(work_ref_ids(r, catalogs));
        }
    }
    for t in listing.trailers() {
        match t {
            Trailer::Work(r) => out.derived.extend(work_ref_ids(r, catalogs)),
            Trailer::Link(a) => out.links.scan(a.as_str().as_bytes()),
        }
    }
    if let Some(a) = entry.work().link() {
        out.links.scan(a.as_str().as_bytes());
    }
    out.text(listing.description(), catalogs);

    let mut text = String::from(kind_word(entry));
    if !listing.description().is_empty() {
        text.push('\n');
        text.push_str(listing.description());
    }
    let tags: Vec<&str> = listing.tags().iter().map(|t| t.as_str()).collect();
    if !tags.is_empty() {
        text.push('\n');
        text.push_str(&tags.join(" "));
    }
    if let Some(a) = entry.work().link() {
        text.push('\n');
        text.push_str(a.as_str());
    }
    let name = slot_name(&entry.slot_bytes()).to_string();
    out.docs.push(Doc {
        item_key: format!("work/{name}"),
        kind: DocKind::Page,
        title: listing.title().to_owned(),
        text,
        link: portal_link(&format!("work/{name}")),
        author: Some(key_b58(publisher)),
        ts: Some(ms(entry.published_at())),
        noindex: unlisted,
        nsfw: false,
        preview: None,
    });
}

/// A person's own store: the profile and the playlists.
fn own(out: &mut Out, owner: PublicKey, store: &Store, catalogs: &[String]) {
    out.derived.extend(person_ids(owner, catalogs));
    let author = key_b58(owner);
    if let Some(profile) = Profile::of(store) {
        let p = profile.content();
        let mut text = p.about().to_owned();
        out.text(p.about(), catalogs);
        for f in p.fields() {
            // `asocial.*` fields are portal settings (feed weights, reputation scope).
            if f.key().starts_with("asocial.") {
                continue;
            }
            out.links.scan(f.value().as_bytes());
            text.push('\n');
            text.push_str(&format!("{}: {}", f.key(), f.value()));
        }
        // Trusted (and followed, a subset written into both tags) people; blocked and
        // ignored keys are not followed.
        for k in p.trusts().iter().chain(p.follows()) {
            out.derived.extend(person_ids(*k, catalogs));
        }
        let name = p.name().trim();
        out.docs.push(Doc {
            item_key: "profile".into(),
            kind: DocKind::Profile,
            title: if name.is_empty() {
                author.clone()
            } else {
                name.to_owned()
            },
            text,
            link: portal_link(&format!("person/{author}")),
            author: Some(author.clone()),
            ts: None,
            noindex: false,
            nsfw: false,
            preview: None,
        });
    }
    for list in Playlists::of(store).iter() {
        let c = list.content();
        out.text(c.description(), catalogs);
        for w in c.works().iter().map(Vec::as_slice).chain(c.cover()) {
            if let Ok(s) = Subject::new(w.to_vec())
                && let Some((publisher, title)) = s.work_parts()
            {
                out.derived.extend(work_ids(publisher, title, catalogs));
            }
        }
        let lid = list.id().to_string();
        out.docs.push(Doc {
            item_key: format!("playlist/{lid}"),
            kind: DocKind::Page,
            title: c.title().to_owned(),
            text: c.description().to_owned(),
            link: portal_link(&format!("playlist/{author}/{lid}")),
            author: Some(author.clone()),
            ts: Some(ms(list.at())),
            noindex: false,
            nsfw: false,
            preview: None,
        });
    }
}

/// A discussion: one `Peep` per comment with text that neither its author deleted nor the page
/// owner hid (with its answers).
fn discussion(
    out: &mut Out,
    subject: &[u8],
    thread: &Thread,
    catalogs: &[String],
) -> anyhow::Result<()> {
    let s = Subject::new(subject.to_vec())
        .map_err(|e| anyhow::anyhow!("asocial discussion subject: {e}"))?;
    let (route, title) = if let Some(owner) = s.page_owner() {
        out.derived.extend(person_ids(owner, catalogs));
        let k = key_b58(owner);
        (format!("person/{k}"), format!("Comment on the page of {k}"))
    } else if let Some((publisher, title)) = s.work_parts() {
        out.derived.extend(work_ids(publisher, title, catalogs));
        (
            format!("work/{}", slot_name(subject)),
            format!("Comment on {title}"),
        )
    } else {
        bail!("asocial discussion subject is neither a person nor a work");
    };
    for c in thread.comments() {
        if c.deleted() || thread.hidden_by_owner(c.id()) {
            continue;
        }
        out.derived.extend(person_ids(c.author(), catalogs));
        for m in c.mentions() {
            out.derived.extend(person_ids(*m, catalogs));
        }
        if let Some(q) = c.quote() {
            if let Some(d) = q.discussion().and_then(|d| discussion_parameters(&d).ok()) {
                out.derived.push(store_id(&d));
            }
            if let Some(k) = q.whose() {
                out.derived.extend(person_ids(k, catalogs));
            }
        }
        if c.text().is_empty() {
            continue; // a repost: nothing said
        }
        out.text(c.text(), catalogs);
        let cid = c.id().to_string();
        out.docs.push(Doc {
            item_key: format!("comment/{cid}"),
            kind: DocKind::Peep,
            title: title.clone(),
            text: c.text().to_owned(),
            link: portal_link(&format!("{route}/{cid}")),
            author: Some(key_b58(c.author())),
            ts: Some(ms(c.written_at())),
            noindex: false,
            nsfw: false,
            preview: None,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use asocial_catalog::{GameKey, Listing, Tag, UnsignedEntry, Work};
    use asocial_identity::{Purpose, SecretKey};
    use asocial_playlist::{PlaylistContent, PlaylistId, withdrawal};
    use asocial_profile::{ProfileContent, ProfileField};
    use asocial_records::{UnsignedRecord, encode_records};
    use asocial_thread::{ItemId, Target, UnsignedComment, UnsignedHide};
    use sha2::{Digest, Sha256};

    fn sk(seed: u8) -> SecretKey {
        SecretKey::from_seed([seed; 32])
    }

    fn pk(seed: u8) -> PublicKey {
        sk(seed).public()
    }

    /// Mined for `params` and signed by `key`, as an asocial writer does it.
    fn signed(key: &SecretKey, params: &StoreParameters, unsigned: UnsignedRecord) -> Record {
        let unsigned = unsigned.mined(params);
        let signature = key.sign(Purpose::Record, &unsigned.statement(params));
        unsigned.signed(params, signature).unwrap()
    }

    fn run(params: &StoreParameters, records: &[Record]) -> Extracted {
        extract(
            &store_id(params),
            &encode_records(records),
            Some(&params.encode()),
        )
        .unwrap()
    }

    fn ids(out: &Extracted) -> BTreeSet<&str> {
        out.discovered.iter().map(|d| d.id.as_str()).collect()
    }

    fn catalogs() -> Vec<String> {
        vec!["asocial".into()]
    }

    fn assert_found(out: &Extracted, want: &[String]) {
        let found = ids(out);
        for id in want {
            assert!(found.contains(id.as_str()), "{id} not discovered");
        }
    }

    /// The vendored records contract is asocial's frozen build (sha256 of `contracts/` at commit
    /// 44b6b92), the one the live portal ships; the current site contract generation of the
    /// pinned crate serves the live portal at [`PORTAL_ID`].
    #[test]
    fn asocial_vendored_code_and_addresses() {
        let wasm = include_bytes!("../../vendor/asocial/asocial_records_contract.wasm");
        assert_eq!(
            hex::encode(Sha256::digest(wasm)),
            "a6b5ae7f69c8dd09c59110dbea21983aaf6e9806be78e295ba539bc0732808cb"
        );
        assert_eq!(
            records_code_hash(),
            "GFJgDcUKCX48Q7b5Z5sUpsVLABggWNggF2XQJMh3Rjcs"
        );
        assert!(is_records(&records_code_hash()));
        assert!(!is_records("11111111111111111111111111111111"));
        let codes = SiteCodes::default();
        assert_eq!(
            bs58::encode(codes.current().unwrap().0).into_string(),
            "9ikfJGBSyRM5YT6AQdJSfQ9SPPFeoGePqa7zCP5EVAtH"
        );
        let publisher: PublicKey = "6e2qtUXtZP1jDPpKKf3ZVNnANdZowJH6UgjtZmsdvLwo"
            .parse()
            .unwrap();
        let portal = codes.addresses(publisher, "asocial portal");
        assert_eq!(bs58::encode(portal[0].0).into_string(), PORTAL_ID);
        // An instance id is BLAKE3(code hash ‖ params), for sites and stores alike.
        let p = directory_parameters("asocial").unwrap();
        let key =
            ContractKey::from_params(records_code_hash(), Parameters::from(p.encode())).unwrap();
        assert_eq!(directory_ids(), [key.encoded_contract_id()]);
        assert_eq!(
            directory_ids(),
            ["6bbcj4xCtDmKztYJrWrrrkvXMQXTrhyP75BzxjBRiUdv"]
        );
    }

    #[test]
    fn asocial_seeds_hold_the_directories_and_the_portal() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../seeds.toml");
        let seeds = crate::seeds::load(&path).unwrap();
        for id in directory_ids()
            .iter()
            .map(String::as_str)
            .chain([PORTAL_ID])
        {
            assert!(
                seeds.contracts.iter().any(|c| c == id),
                "{id} missing from seeds.toml"
            );
        }
        assert!(
            seeds
                .sources
                .iter()
                .any(|(c, repo)| c == PORTAL_ID && repo == "https://gitlab.com/porky11/asocial")
        );
    }

    fn entry(publisher: &SecretKey, listing: Listing, work: Work, at: u64) -> UnsignedRecord {
        UnsignedEntry::new(publisher.public(), work, listing, at)
            .record()
            .unwrap()
    }

    #[test]
    fn asocial_works_store() {
        let p = sk(1);
        let params = works_parameters("asocial", p.public()).unwrap();
        let game_site = SiteCodes::default().addresses(p.public(), "Slimer");
        let other = "E4m5WbaC4cdbpDjL82WfYUnrM9iMnfaaN8Tsn7UHPMjZ";
        let description = format!(
            "Stick to walls. See freenet:{other} and asocial://{}/Lava%20Run, \
             code at https://gitlab.com/someone/slimer",
            pk(3)
        );
        let listing = Listing::new("Slimer", None)
            .unwrap()
            .with_description(&description)
            .unwrap()
            .with_tags(["platformer".parse::<Tag>().unwrap()].into())
            .unwrap()
            .with_trailers(vec![Trailer::Work(
                WorkRef::new(pk(4), "Slimer trailer").unwrap(),
            )])
            .unwrap();
        let listed = entry(&p, listing, Work::page(game_site[0]), 1_700_000_000);
        let hidden = Listing::new("Secret", None)
            .unwrap()
            .with_visibility(Visibility::Unlisted);
        let unlisted = entry(&p, hidden, Work::page(GameKey([9; 32])), 1_700_000_001);
        let gone = entry(
            &p,
            Listing::new("Gone", None).unwrap(),
            Work::Withdrawn,
            1_700_000_002,
        );
        let address = Work::Link("https://example.org/x".parse().unwrap());
        let link = entry(
            &p,
            Listing::new("Homepage", None).unwrap(),
            address,
            1_700_000_003,
        );
        // Signed by someone else: the owner-only store does not take it.
        let intruder = sk(2);
        let spam = Listing::new("Spam", None).unwrap();
        let forged = signed(
            &intruder,
            &params,
            entry(&intruder, spam, Work::page(GameKey([8; 32])), 5),
        );
        let records: Vec<Record> = [listed, unlisted, gone, link]
            .into_iter()
            .map(|r| signed(&p, &params, r))
            .chain([forged])
            .collect();

        let out = run(&params, &records);
        let docs: Vec<(&str, bool)> = out
            .docs
            .iter()
            .map(|d| (d.title.as_str(), d.noindex))
            .collect();
        assert_eq!(
            docs,
            [("Homepage", false), ("Secret", true), ("Slimer", false)]
        );
        let d = &out.docs[2];
        assert_eq!(d.kind, DocKind::Page);
        assert_eq!(d.text, format!("game\n{description}\nplatformer"));
        let subject = Subject::work(p.public(), "Slimer").unwrap();
        let slot = slot_name(subject.as_bytes()).to_string();
        assert_eq!(d.link, format!("freenet:{PORTAL_ID}/#work/{slot}"));
        assert_eq!(d.item_key, format!("work/{slot}"));
        assert_eq!(d.author, Some(p.public().to_string()));
        assert_eq!(d.ts, Some(1_700_000_000_000));
        assert_eq!(out.docs[0].text, "link\nhttps://example.org/x");

        let mut want = vec![
            store_id(&discussion_parameters(&subject).unwrap()),
            other.to_owned(),
        ];
        // The publisher, but not this store itself.
        want.extend(
            person_ids(p.public(), &catalogs())
                .into_iter()
                .filter(|i| *i != store_id(&params)),
        );
        want.extend(game_site.iter().map(|k| bs58::encode(k.0).into_string()));
        want.extend(work_ids(pk(3), "Lava Run", &catalogs()));
        want.extend(work_ids(pk(4), "Slimer trailer", &catalogs()));
        assert_found(&out, &want);
        // Not its own id, nor the withdrawn or the unlisted work's discussion, nor the unlisted
        // work's site.
        let found = ids(&out);
        assert!(!found.contains(store_id(&params).as_str()));
        for title in ["Gone", "Secret"] {
            let s = Subject::work(p.public(), title).unwrap();
            assert!(!found.contains(store_id(&discussion_parameters(&s).unwrap()).as_str()));
        }
        assert!(!found.contains(bs58::encode([9; 32]).into_string().as_str()));
        assert!(out.discovered.iter().all(|d| !d.candidate));
        assert_eq!(out.code_links, ["https://gitlab.com/someone/slimer"]);
    }

    #[test]
    fn asocial_own_store() {
        let o = sk(1);
        let params = own_store(o.public()).unwrap();
        let profile = ProfileContent::new(
            "Ada",
            "I make *small* games.",
            [pk(2)].into(),
            [pk(6)].into(),
        )
        .unwrap()
        .with_fields(vec![
            ProfileField::new("gitlab", "https://gitlab.com/ada/games").unwrap(),
            ProfileField::new("asocial.feed", "aging=8").unwrap(),
        ])
        .unwrap();
        let profile = profile.record(o.public(), 10).unwrap();
        let work = Subject::work(pk(3), "Lava Run").unwrap();
        let list = PlaylistContent::new("Best platformers")
            .unwrap()
            .with_description("Jump!")
            .unwrap()
            .with_works(vec![work.as_bytes().to_vec()])
            .unwrap();
        let id = PlaylistId([7; 16]);
        let list = list.record(o.public(), id, 20).unwrap();
        let gone = withdrawal(o.public(), PlaylistId([8; 16]), 21).unwrap();
        let records: Vec<Record> = [profile, list, gone]
            .into_iter()
            .map(|r| signed(&o, &params, r))
            .collect();

        let out = run(&params, &records);
        assert_eq!(out.docs.len(), 2);
        let (p, l) = (&out.docs[0], &out.docs[1]);
        assert_eq!(
            (p.kind, p.title.as_str(), p.item_key.as_str()),
            (DocKind::Profile, "Ada", "profile")
        );
        assert_eq!(
            p.text,
            "I make *small* games.\ngitlab: https://gitlab.com/ada/games"
        );
        let key = o.public().to_string();
        assert_eq!(p.link, format!("freenet:{PORTAL_ID}/#person/{key}"));
        assert_eq!(
            (l.kind, l.title.as_str(), l.text.as_str()),
            (DocKind::Page, "Best platformers", "Jump!")
        );
        assert_eq!(l.link, format!("freenet:{PORTAL_ID}/#playlist/{key}/{id}"));
        assert_eq!(l.ts, Some(20_000));
        let mut want = person_ids(pk(2), &catalogs());
        want.extend(work_ids(pk(3), "Lava Run", &catalogs()));
        assert_found(&out, &want);
        // Blocked people are not followed.
        let found = ids(&out);
        assert!(
            person_ids(pk(6), &catalogs())
                .iter()
                .all(|id| !found.contains(id.as_str()))
        );
        assert_eq!(out.code_links, ["https://gitlab.com/ada/games"]);
    }

    fn comment(
        author: &SecretKey,
        params: &StoreParameters,
        parent: Target,
        at: u64,
        text: &str,
    ) -> (Record, ItemId) {
        let c = UnsignedComment::new(author.public(), parent, at, text).unwrap();
        (signed(author, params, c.record().unwrap()), c.id())
    }

    #[test]
    fn asocial_work_discussion() {
        let subject = Subject::work(pk(1), "Slimer").unwrap();
        let params = discussion_parameters(&subject).unwrap();
        let (a, b) = (sk(2), sk(3));
        let (first, _) = comment(&a, &params, Target::Subject, 100, "Great game");
        let mentioning = UnsignedComment::new(b.public(), Target::Subject, 101, "@Eve look")
            .unwrap()
            .with_mentions([pk(5)])
            .unwrap();
        let mention_id = mentioning.id();
        let mentioning = signed(&b, &params, mentioning.record().unwrap());
        let (deleted, deleted_id) = comment(&b, &params, Target::Subject, 102, "oops");
        let mut thread = Thread::new(params.clone());
        thread.insert(deleted.clone()).unwrap();
        let deletion = thread
            .comment(deleted_id)
            .unwrap()
            .deletion(103)
            .record()
            .unwrap();
        let deletion = signed(&b, &params, deletion);
        // A record signed for another store does not verify here.
        let elsewhere = discussion_parameters(&Subject::work(pk(1), "Other").unwrap()).unwrap();
        let (stray, _) = comment(&a, &elsewhere, Target::Subject, 104, "wrong store");

        let out = run(&params, &[first, mentioning, deleted, deletion, stray]);
        let texts: BTreeSet<&str> = out.docs.iter().map(|d| d.text.as_str()).collect();
        assert_eq!(texts, ["Great game", "@Eve look"].into());
        let d = out.docs.iter().find(|d| d.text == "@Eve look").unwrap();
        assert_eq!(d.kind, DocKind::Peep);
        assert_eq!(d.title, "Comment on Slimer");
        assert_eq!(d.ts, Some(101_000));
        assert_eq!(d.author, Some(pk(3).to_string()));
        let slot = slot_name(subject.as_bytes());
        assert_eq!(
            d.link,
            format!("freenet:{PORTAL_ID}/#work/{slot}/{mention_id}")
        );
        assert_eq!(d.item_key, format!("comment/{mention_id}"));
        let mut want = person_ids(pk(1), &catalogs());
        want.extend(person_ids(pk(2), &catalogs()));
        want.extend(person_ids(pk(5), &catalogs()));
        assert_found(&out, &want);
    }

    #[test]
    fn asocial_page_discussion_respects_owner_hides() {
        let owner = sk(1);
        let params = discussion_parameters(&Subject::person(owner.public())).unwrap();
        let (a, b) = (sk(2), sk(3));
        let (kept, _) = comment(&a, &params, Target::Subject, 100, "Hi Ada");
        let (spam, spam_id) = comment(&b, &params, Target::Subject, 101, "buy stuff");
        let (answer, _) = comment(&a, &params, Target::Comment(spam_id), 102, "answer to spam");
        let (other, other_id) = comment(&b, &params, Target::Subject, 103, "still here");
        let hidden = asocial_thread::Visibility::Hidden;
        let hide = UnsignedHide::new(owner.public(), spam_id, hidden, 104)
            .record()
            .unwrap();
        let hide = signed(&owner, &params, hide);
        // A hide by anyone but the page's owner does not count.
        let not_owner = UnsignedHide::new(a.public(), other_id, hidden, 105)
            .record()
            .unwrap();
        let not_owner = signed(&a, &params, not_owner);

        let out = run(&params, &[kept, spam, answer, other, hide, not_owner]);
        let texts: BTreeSet<&str> = out.docs.iter().map(|d| d.text.as_str()).collect();
        assert_eq!(texts, ["Hi Ada", "still here"].into());
        let key = owner.public().to_string();
        assert!(
            out.docs
                .iter()
                .all(|d| d.title == format!("Comment on the page of {key}"))
        );
        let prefix = format!("freenet:{PORTAL_ID}/#person/{key}/");
        assert!(out.docs.iter().all(|d| d.link.starts_with(&prefix)));
    }

    #[test]
    fn asocial_directory_and_other_stores() {
        // Little proof of work, so the test mines fast; the extractor reads the rules from the
        // parameters.
        let params = StoreParameters::new(None, 4, 16, b"directory\0asocial").unwrap();
        let pointer = |k: &SecretKey, at| {
            signed(
                k,
                &params,
                asocial_catalog::pointer(k.public(), at).unwrap(),
            )
        };
        let out = run(&params, &[pointer(&sk(1), 1), pointer(&sk(2), 2)]);
        assert!(out.docs.is_empty());
        let mut want = person_ids(pk(1), &catalogs());
        want.extend(person_ids(pk(2), &catalogs()));
        assert_eq!(ids(&out), want.iter().map(String::as_str).collect());

        // Another catalog's directory also leads to the works stores in that catalog.
        let games = StoreParameters::new(None, 4, 16, b"directory\0games").unwrap();
        let record = signed(&sk(1), &games, asocial_catalog::pointer(pk(1), 1).unwrap());
        let out = run(&games, &[record]);
        assert!(ids(&out).contains(store_id(&works_parameters("games", pk(1)).unwrap()).as_str()));

        // Direct messages are never read, whatever the state holds.
        let name = [b"mailbox\0".as_slice(), &[1; 32]].concat();
        let mailbox = StoreParameters::new(None, 0, 16, &name).unwrap();
        let out = extract(&store_id(&mailbox), b"garbage", Some(&mailbox.encode())).unwrap();
        assert_eq!(out, Extracted::default());

        // Parameters are required, must be this contract's, and the state must decode.
        let id = store_id(&params);
        assert!(extract(&id, b"", None).is_err());
        assert!(extract(&id, b"", Some(&games.encode())).is_err());
        assert!(extract(&id, b"\x01\x02", Some(&params.encode())).is_err());
        assert!(extract(&id, b"", Some(b"\x09")).is_err());
    }

    #[test]
    fn asocial_asset_links() {
        let text = format!(
            "see (asocial://{}/Lava%20Run?catalog=games) and asocial://nope",
            pk(3)
        );
        let (links, rest) = asset_links(&text);
        assert_eq!(
            rest.trim_end(),
            format!(
                "see ({}) and asocial://nope",
                " ".repeat(text.find(')').unwrap() - 5)
            )
        );
        assert_eq!(links.len(), 1);
        let l = &links[0];
        assert_eq!(
            (l.publisher(), l.work(), l.catalog()),
            (pk(3), "Lava Run", Some("games"))
        );
    }

    /// Reads the live network through the local node (≤ 10 GETs): the directory, the own and
    /// works stores of the first publishers, and the discussion of one work.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs a local Freenet node"]
    async fn asocial_live_network() {
        use crate::node::{DEFAULT_URL, Node};
        let node = Node::new(DEFAULT_URL, 2, std::time::Duration::from_secs(90));
        let mut gets = 0;
        let mut get = async |id: &str| -> Option<Extracted> {
            gets += 1;
            assert!(gets <= 10);
            let Some(f) = node.get(id, true).await.unwrap() else {
                println!("{id}: not found");
                return None;
            };
            let code = f.code.unwrap();
            assert!(is_records(&code.hash), "{id}: code {}", code.hash);
            let out = extract(id, &f.state, Some(&code.params)).unwrap();
            let params = StoreParameters::decode(&code.params).unwrap();
            println!(
                "{id} {:?}: {} bytes, {} records, {} docs ({} indexed), {} discovered",
                String::from_utf8_lossy(params.name()),
                f.state.len(),
                Store::read_records(&f.state).unwrap().len(),
                out.docs.len(),
                out.docs.iter().filter(|d| !d.noindex).count(),
                out.discovered.len()
            );
            for d in out.docs.iter().take(4) {
                let text: String = d.text.chars().take(70).collect();
                println!("  {:?} {:?} {text:?} {}", d.kind, d.title, d.link);
            }
            Some(out)
        };
        let directory = get(&directory_ids()[0])
            .await
            .expect("the directory is served");
        // `person_ids` order: own store, page discussion, works store.
        let mut work = None;
        for person in directory.discovered.chunks(3).take(4) {
            get(&person[0].id).await;
            if let Some(works) = get(&person[2].id).await
                && work.is_none()
            {
                work = works.docs.into_iter().find(|d| !d.noindex);
            }
        }
        if let Some(w) = work {
            let publisher: PublicKey = w.author.unwrap().parse().unwrap();
            let subject = Subject::work(publisher, &w.title).unwrap();
            get(&store_id(&discussion_parameters(&subject).unwrap())).await;
        }
    }

    /// Through the crawler's one processing path (crawl and `reprocess` alike): classified by
    /// code hash, extracted from the stored parameters, indexed, and what it leads to queued.
    /// Without parameters the contract fails instead.
    #[test]
    fn asocial_store_through_the_processing_path() {
        use crate::blobs::Blobs;
        use crate::crawl::{Crawler, Input, Outcome};
        use crate::store::Status;
        use crate::text_index::TextIndex;

        let o = sk(1);
        let params = own_store(o.public()).unwrap();
        let profile = ProfileContent::new("Ada", "pixel meadows", [].into(), [].into()).unwrap();
        let state = encode_records(&[signed(&o, &params, profile.record(o.public(), 10).unwrap())]);
        let id = store_id(&params);
        let raw = params.encode();
        let hash = records_code_hash();
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::store::Store::open_in_memory().unwrap();
        store.add_seed(&id).unwrap();
        let index = TextIndex::open_in_ram().unwrap();
        let blobs = Blobs::open(dir.path()).unwrap();
        let mut c = Crawler::new(&mut store, &index, &blobs).unwrap();
        let input = |params| Input {
            id: &id,
            code_hash: &hash,
            state: &state,
            params,
            render_blob: None,
            now: 0,
        };
        let failed = c.process(&input(None), |_, _| Ok(())).unwrap();
        assert!(matches!(failed, Outcome::Failed(why) if why.contains("no stored parameters")));
        let done = c.process(&input(Some(&raw)), |_, _| Ok(())).unwrap();
        assert!(matches!(done, Outcome::Processed));
        drop(c);
        assert_eq!(store.kind(&id).unwrap().as_deref(), Some("asocial-store"));
        let hits = index.query("meadows", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Ada");
        let page = store_id(&discussion_parameters(&Subject::person(o.public())).unwrap());
        assert_eq!(store.status(&page).unwrap(), Some(Status::Pending));
    }
}

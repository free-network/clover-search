//! Delta (<https://github.com/freenet/delta>): a website builder whose every site is its
//! own `site-contract` instance, shown by Delta's single web container [`CONTAINER_ID`].
//!
//! A site is addressed by its 10-char *prefix* (the first 10 base58 chars of the owner's
//! verifying key). The contract params are CBOR `SiteParameters { prefix }`, so anyone
//! who knows a prefix can derive the site's id from the site contract's code hash. The
//! UI routes to a site as `<container>/#<prefix>[/<page id>[/<slug>]]`, which is also
//! what Atlas's app registry maps `app:delta/<prefix>` to.
//!
//! The site contract re-keys on every change to Delta's `common/` or contract, so its
//! current code hash is resolved through Delta's signed pointer record
//! (freenet-migrate pointer contract, `delta.site-contract`); the generations known at
//! the pinned commit ([`KNOWN_SITE_CODE_HASHES`]) are classified too.
//!
//! The state is CBOR `SiteState`: the owner key, an owner-signed config (name,
//! description) and owner-signed pages of markdown. One doc per page.

use std::sync::LazyLock;

use anyhow::{Context, Result, anyhow, bail};
use delta_core::{PageId, SiteParameters, SiteState, pubkey_to_prefix};
use ed25519_dalek::VerifyingKey;
use freenet_migrate::contract_id_from_code_hash_b58;
use freenet_migrate::pointer::{PointerFloor, PointerOutcome, PointerResolver};
use freenet_stdlib::prelude::Parameters;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use regex::Regex;

use super::links::LinkSet;
use super::website::normalize;
use super::{Doc, DocKind, Extracted};

/// Delta's web container (Delta `FREENET.md`; never re-keyed for a UI release).
pub const CONTAINER_ID: &str = "EqJ5YpEEV3XLqEvKWLQHFhGAac2qXzSUoE6k2zbdnXBr";
/// Delta's author verifying key (base58; Delta `FREENET.md`, there written
/// `river:v1:vk:<this>`): the trust anchor of its pointer records. Its 32 bytes are the
/// web container's params.
pub const AUTHOR_VK: &str = "54RwkjvbrXRzjyg4z2EbNCzw3Qwx5YpWQegpMyCTwibE";
/// `app_id` of the pointer naming the site contract's current code hash.
pub const SITE_POINTER_APP_ID: &str = "delta.site-contract";
/// Pointer contract id for [`SITE_POINTER_APP_ID`] (Delta `FREENET.md`); derived and
/// checked in tests.
pub const SITE_POINTER_ID: &str = "6a8ZBaFft9wVFd1mAWVRRZepXXrnQNzRCD5tqM71hBm5";
/// Atlas app slug of Delta; its resource is a site prefix.
pub const ATLAS_APP: &str = "delta";
/// Length of a site prefix (`delta_core::SITE_PREFIX_LEN`).
pub const PREFIX_LEN: usize = delta_core::SITE_PREFIX_LEN;
/// Site contract code hashes (hex) known at the pinned commit: the generation the pointer
/// named then (`pointer-records.toml`), then every retired one (`legacy_contracts.toml`,
/// C1–C10). C10 predates the prefix params, so its ids don't derive from a prefix.
pub const KNOWN_SITE_CODE_HASHES: [&str; 11] = [
    "90bc44f4f2e76aeb5aec732920c1d73ffa3d108f6e661ad84474774b246fabe3",
    "1188d108180a4143e6e4107b193cb90d5c08644e3830499f46186f141f182e81",
    "b92da83dae278fcdc237d976ec926ee2fdca20e817662ae8a3aeaf09aaf47fa4",
    "53e3395f42d563e6095e6b21d76d6dbcb9db2fc4068fc6705a353f6f46f48778",
    "6837a66d8ba5481a6256300368d25caa2250b3a586db372a938e65c2f06b6346",
    "8e36f95d436899960cf31afd76586837a3bf9f91483dcd09d26483ad02823c53",
    "7f81b4d6c7ff15eb6c8b5c5573b6911b2f076ccde7feaef6c4f8d16402c1acba",
    "192b171dc49e97c3b7ac014fcd7d932d6275b6917c944a76a2aec86613a6f8d2",
    "64595b28b031014b36c0efd584ded78159c5ec584b5abd984c733696fd9e1915",
    "fd0e78e98d082269537c05e9c150cb88b95552e7b286f80242a2edf26637266f",
    "d2034ea8d646885e2fd9ff04c9cb5506686cbeeb06a67ecc8a6eeca643991794",
];

/// [`KNOWN_SITE_CODE_HASHES`] in base58, as the node reports code hashes.
pub static KNOWN_SITE_CODE_HASHES_B58: LazyLock<Vec<String>> = LazyLock::new(|| {
    KNOWN_SITE_CODE_HASHES
        .iter()
        .map(|h| bs58::encode(hex::decode(h).expect("code hash constant is hex")).into_string())
        .collect()
});

/// The site contract code hash named by a verified pointer record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSite {
    /// Pointer version; persist with `code_hash` as the next anti-rollback floor.
    pub version: u32,
    pub code_hash: [u8; 32],
}

fn author_vk() -> VerifyingKey {
    let mut bytes = [0u8; 32];
    bs58::decode(AUTHOR_VK)
        .onto(&mut bytes)
        .expect("Delta author key is base58");
    VerifyingKey::from_bytes(&bytes).expect("Delta author key is an ed25519 key")
}

fn resolver(floor: PointerFloor) -> PointerResolver {
    PointerResolver::new(&author_vk(), SITE_POINTER_APP_ID.as_bytes(), floor)
        .expect("Delta author key and app id are valid pointer params")
}

/// Pointer contract id derived from the author key and app id.
pub fn site_pointer_id() -> String {
    resolver(PointerFloor::never_resolved())
        .pointer_id()
        .to_string()
}

/// Verifies the pointer contract's state against Delta's author key and `floor` and
/// returns the current site contract code hash. Withdrawn, stale, competing or empty
/// records are errors.
pub fn resolve_site_pointer(pointer_state: &[u8], floor: PointerFloor) -> Result<ResolvedSite> {
    let mut r = resolver(floor);
    let id = r.pointer_id();
    r.next_action();
    if !r.on_response(id, pointer_state) {
        bail!("Delta pointer resolver refused the response");
    }
    let outcome = r
        .take_outcome()
        .ok_or_else(|| anyhow!("Delta pointer resolver produced no outcome"))?
        .map_err(|e| anyhow!("Delta site pointer {id}: {e}"))?;
    match &outcome {
        PointerOutcome::Resolved(p) | PointerOutcome::Unchanged(p) => Ok(ResolvedSite {
            version: p.version(),
            code_hash: p.code_hash(),
        }),
        other => bail!("Delta site pointer {id} did not resolve: {other:?}"),
    }
}

/// True if `s` has the shape of a site prefix: exactly 10 base58 chars.
pub fn is_prefix(s: &str) -> bool {
    s.len() == PREFIX_LEN && bs58::decode(s).into_vec().is_ok()
}

/// The site contract id of `prefix` under the site contract with `code_hash` (base58):
/// params = CBOR(`SiteParameters { prefix }`).
pub fn site_id(prefix: &str, code_hash: &str) -> Result<String> {
    if !is_prefix(prefix) {
        bail!("{prefix:?} is not a Delta site prefix");
    }
    let mut params = Vec::new();
    ciborium::ser::into_writer(
        &SiteParameters {
            prefix: prefix.to_owned(),
        },
        &mut params,
    )
    .context("encoding Delta site params")?;
    Ok(
        contract_id_from_code_hash_b58(code_hash, &Parameters::from(params))
            .with_context(|| format!("code hash {code_hash:?} is not 32 bytes of base58"))?
            .to_string(),
    )
}

/// The site prefix of a Delta hash route `#<prefix>[/<page id>[/<slug>]]` (Delta
/// `ui/src/state.rs` `parse_hash_route`).
pub fn parse_hash_route(route: &str) -> Option<&str> {
    let route = route.trim_start_matches('#').trim_start_matches('/');
    let prefix = route.split('/').next()?;
    is_prefix(prefix).then_some(prefix)
}

/// `<container>[/][?query]#[/]<prefix>`: a link into a Delta site.
static CONTAINER_ROUTE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(&format!(
        r#"{CONTAINER_ID}/?(?:\?[^#\s"'<>]*)?#/?([1-9A-HJ-NP-Za-km-z]{{{PREFIX_LEN}}})"#
    ))
    .unwrap()
});

/// Site prefixes of the links into Delta sites (`…{CONTAINER_ID}/#<prefix>…`) in `bytes`.
pub fn scan_site_links(bytes: &[u8]) -> impl Iterator<Item = &str> {
    CONTAINER_ROUTE.captures_iter(bytes).filter_map(|cap| {
        let m = cap.get(1).unwrap();
        // The prefix must end at a token boundary, not inside a longer word.
        if bytes.get(m.end()).is_some_and(u8::is_ascii_alphanumeric) {
            return None;
        }
        std::str::from_utf8(m.as_bytes()).ok()
    })
}

/// Delta's share link for a page: `freenet:<container>/#<prefix>/<page id>/<slug>`, the
/// route Delta's UI builds (`ui/src/state.rs` `build_hash_route`).
pub fn page_link(prefix: &str, page_id: PageId, title: &str) -> String {
    format!(
        "freenet:{CONTAINER_ID}/#{prefix}/{page_id}/{}",
        slugify(title)
    )
}

/// Delta's `ui/src/components/page_view.rs` `slugify` (LGPL-3.0).
fn slugify(title: &str) -> String {
    title
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

/// A site's state → one `Page` doc per page. The state must verify: the owner key must
/// give the prefix `id` derives from under `code_hash`, and every signature must be the
/// owner's. An empty or unclaimed state gives nothing. Links come from page titles and
/// markdown; links into other Delta sites are reported as prefixes in `delta_sites`.
pub fn extract_site(id: &str, code_hash: &str, state: &[u8]) -> Result<Extracted> {
    if state.is_empty() {
        return Ok(Extracted::default());
    }
    let st: SiteState = ciborium::de::from_reader(state).context("decoding Delta site state")?;
    if st.is_uninitialized() {
        return Ok(Extracted::default());
    }
    let prefix = pubkey_to_prefix(&st.owner);
    let derived = site_id(&prefix, code_hash)?;
    if derived != id {
        bail!("Delta site owner prefix {prefix} gives id {derived}, not {id}");
    }
    st.verify(&SiteParameters {
        prefix: prefix.clone(),
    })
    .map_err(|e| anyhow!("Delta site state does not verify: {e}"))?;

    let mut links = LinkSet::new(id);
    let mut sites = Vec::new();
    let mut docs = Vec::new();
    for (&page_id, page) in &st.pages {
        links.scan(page.title.as_bytes());
        links.scan(page.content.as_bytes());
        let content = resolve_wiki_links(&page.content, &st);
        let (text, hash_routes) = markdown_text(&content);
        sites.extend(hash_routes);
        let title = normalize(&page.title);
        let title = if title.is_empty() {
            normalize(&st.config.config.name)
        } else {
            title
        };
        docs.push(Doc {
            item_key: page_id.to_string(),
            kind: DocKind::Page,
            link: page_link(&prefix, page_id, &page.title),
            title,
            text,
            author: None,
            ts: Some(page.updated_at.saturating_mul(1000)),
            noindex: false,
            nsfw: false,
            preview: None,
            media: None,
            reply_to: None,
            repost_of: None,
            attachments: Vec::new(),
        });
    }
    let mut ex = Extracted {
        docs,
        ..links.into_extracted()
    };
    for p in sites {
        if !ex.delta_sites.contains(&p) {
            ex.delta_sites.push(p);
        }
    }
    ex.delta_sites.retain(|p| *p != prefix);
    Ok(ex)
}

/// `[[page id|Display]]`, `[[Title|Display]]`, `[[page id]]`, `[[Title]]`.
static WIKI_LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[\[([^\[\]]*)\]\]").unwrap());

/// Delta's page links as the text the UI shows: the display text, else the linked page's
/// title (by id), else the text between the brackets.
fn resolve_wiki_links(content: &str, st: &SiteState) -> String {
    WIKI_LINK
        .replace_all(content, |cap: &regex::Captures| {
            let inner = &cap[1];
            if let Some((_, display)) = inner.split_once('|') {
                return display.to_owned();
            }
            let inner = inner.trim();
            match inner.parse::<PageId>() {
                Ok(id) => st
                    .pages
                    .get(&id)
                    .map(|p| p.title.clone())
                    .unwrap_or_default(),
                Err(_) => inner.to_owned(),
            }
        })
        .into_owned()
}

/// The visible text of a page's markdown (GFM, as Delta renders it) and the prefixes of
/// relative `#<prefix>` links in it. Raw HTML is left out: Delta doesn't render it.
fn markdown_text(markdown: &str) -> (String, Vec<String>) {
    let opts = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES;
    let mut text = String::new();
    let mut routes = Vec::new();
    for event in Parser::new_ext(markdown, opts) {
        match event {
            Event::Text(t) | Event::Code(t) | Event::InlineMath(t) | Event::DisplayMath(t) => {
                text.push_str(&t);
            }
            Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) => {
                if dest_url.starts_with('#')
                    && let Some(p) = parse_hash_route(&dest_url)
                {
                    routes.push(p.to_owned());
                }
            }
            // Inline elements end inside a word ("*tulips*." is "tulips.").
            Event::End(
                TagEnd::Emphasis
                | TagEnd::Strong
                | TagEnd::Strikethrough
                | TagEnd::Superscript
                | TagEnd::Subscript
                | TagEnd::Link
                | TagEnd::Image,
            ) => {}
            Event::SoftBreak | Event::HardBreak | Event::End(_) => text.push(' '),
            _ => {}
        }
    }
    (normalize(&text), routes)
}

#[cfg(any(test, feature = "test-util"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
pub mod tests {
    use delta_core::{Page, SignedPageDeletion, SiteConfig};
    use ed25519_dalek::SigningKey;

    use super::*;

    /// `state` of the `delta.site-contract` record in Delta's `pointer-records.toml` at
    /// the pinned commit.
    pub const POINTER_STATE_HEX: &str = "0000000190bc44f4f2e76aeb5aec732920c1d73ffa3d108f6e661ad84474774b246fabe359b78970b1853843340b8862e2330ad946f02fd801e44803d81e1de4a3b583909d74277582215312ccb196e0faadeda0365b4b0b25a9bf32083e5a4b40ca8507";
    /// `state` of its `delta.site-delegate` record (same author, other app id).
    const DELEGATE_POINTER_STATE_HEX: &str = "0000000106b7e80f59412b47e86f175547104eb20801642c4b06d2d2b4c4ac759b4f848ed251f56ff33d25530d9527079e9367014e4f1552515b86a8a28047c41cb67cd4e71568c1c1e3327a8ec3c9b8eefa2233e376f9cc6f5a33abecf43a8ef17c020b";

    /// The code hash (base58) the pinned pointer record names.
    pub fn current_hash() -> String {
        KNOWN_SITE_CODE_HASHES_B58[0].clone()
    }

    #[test]
    fn pointer() {
        assert_eq!(site_pointer_id(), SITE_POINTER_ID);
        // The author key is the web container's params (`published-contract/webapp.parameters`).
        assert_eq!(
            hex::encode(author_vk().as_bytes()),
            "3c4fb1c726ac4bccc564fea5d1d74100ec5477605bfec868dea60879d9b6d975"
        );
        let state = hex::decode(POINTER_STATE_HEX).unwrap();
        let r = resolve_site_pointer(&state, PointerFloor::never_resolved()).unwrap();
        assert_eq!(r.version, 1);
        assert_eq!(hex::encode(r.code_hash), KNOWN_SITE_CODE_HASHES[0]);

        let mut bad = state.clone();
        bad[10] ^= 1;
        assert!(resolve_site_pointer(&bad, PointerFloor::never_resolved()).is_err());
        assert!(resolve_site_pointer(&[], PointerFloor::never_resolved()).is_err());
        let delegate = hex::decode(DELEGATE_POINTER_STATE_HEX).unwrap();
        assert!(resolve_site_pointer(&delegate, PointerFloor::never_resolved()).is_err());
        let newer = PointerFloor::at(2, r.code_hash).unwrap();
        assert!(resolve_site_pointer(&state, newer).is_err());
    }

    #[test]
    fn ids_and_links() {
        // As Delta's UI derives them: `ContractKey::from_params_and_code(cbor(params), wasm)`.
        let hash = current_hash();
        let params = {
            let mut b = Vec::new();
            ciborium::ser::into_writer(
                &SiteParameters {
                    prefix: "CRAJo2T4Hr".into(),
                },
                &mut b,
            )
            .unwrap();
            b
        };
        let key =
            freenet_stdlib::prelude::ContractKey::from_params(&hash, Parameters::from(params))
                .unwrap();
        assert_eq!(
            site_id("CRAJo2T4Hr", &hash).unwrap(),
            key.encoded_contract_id()
        );
        assert_ne!(
            site_id("CRAJo2T4Hr", &KNOWN_SITE_CODE_HASHES_B58[1]).unwrap(),
            key.encoded_contract_id()
        );
        assert!(site_id("CRAJo2T4H", &hash).is_err());
        assert!(site_id("CRAJo2T4H0", &hash).is_err());

        assert_eq!(parse_hash_route("#CRAJo2T4Hr/3/about"), Some("CRAJo2T4Hr"));
        assert_eq!(parse_hash_route("/CRAJo2T4Hr"), Some("CRAJo2T4Hr"));
        assert_eq!(parse_hash_route("#section"), None);

        let html = format!(
            r#"<a href="/v1/contract/web/{CONTAINER_ID}/#AmcVD92D3U/2/x">a</a>
               freenet:{CONTAINER_ID}/?x=1#/CRAJo2T4Hr and {CONTAINER_ID}#CRAJo2T4Hrr
               https://freenet.org/open#{CONTAINER_ID}"#
        );
        let found: Vec<_> = scan_site_links(html.as_bytes()).collect();
        assert_eq!(found, ["AmcVD92D3U", "CRAJo2T4Hr"]);

        assert_eq!(
            page_link("CRAJo2T4Hr", 3, "Hello, World!"),
            format!("freenet:{CONTAINER_ID}/#CRAJo2T4Hr/3/hello--world")
        );
    }

    pub fn prefix_of(owner: &SigningKey) -> String {
        pubkey_to_prefix(&owner.verifying_key())
    }

    /// A site signed like Delta's UI signs one, and its id under the current hash.
    pub fn site_fixture(owner: &SigningKey, pages: &[(PageId, &str, &str)]) -> (String, Vec<u8>) {
        let config = SiteConfig {
            version: 1,
            name: "Clover Garden".into(),
            description: "seeds".into(),
        };
        let mut st = SiteState::new(config, owner);
        for &(id, title, content) in pages {
            let page = Page::new(id, title.into(), content.into(), 1_700_000_000 + id, owner);
            st.upsert_page(id, page, &owner.verifying_key()).unwrap();
        }
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&st, &mut bytes).unwrap();
        let id = site_id(&pubkey_to_prefix(&owner.verifying_key()), &current_hash()).unwrap();
        (id, bytes)
    }

    #[test]
    fn site() {
        let owner = SigningKey::from_bytes(&[3; 32]);
        let prefix = pubkey_to_prefix(&owner.verifying_key());
        let other = SigningKey::from_bytes(&[4; 32]);
        let other_prefix = pubkey_to_prefix(&other.verifying_key());
        let river = super::super::river::RIVER_WEB_APP;
        let home = format!(
            "# Welcome\n\nSee [[2|our *plans*]] and [[2]] or [[Missing Title]].\n\n\
             <div>raw html</div>\n\n| a | b |\n|---|---|\n| `cell` | two |\n\n\
             A [friend](#{other_prefix}/1/home), [self](#{prefix}/2), [anchor](#top), \
             [mail](freenet:{CONTAINER_ID}/#AmcVD92D3U) and freenet:{river}. \
             Code at https://github.com/Owner/Garden."
        );
        let (id, state) = site_fixture(
            &owner,
            &[(1, "Home", &home), (2, "Plans", "Plant *tulips*.")],
        );
        let ex = extract_site(&id, &current_hash(), &state).unwrap();

        assert_eq!(ex.docs.len(), 2);
        let d = &ex.docs[0];
        assert_eq!(
            (d.item_key.as_str(), d.title.as_str(), d.kind),
            ("1", "Home", DocKind::Page)
        );
        assert_eq!(d.link, format!("freenet:{CONTAINER_ID}/#{prefix}/1/home"));
        assert_eq!(d.ts, Some(1_700_000_001_000));
        assert!(
            d.text
                .starts_with("Welcome See our plans and Plans or Missing Title."),
            "{}",
            d.text
        );
        assert!(d.text.contains("a b cell two"), "{}", d.text);
        assert!(!d.text.contains("raw html"), "{}", d.text);
        assert!(!d.text.contains("[["), "{}", d.text);
        assert_eq!(ex.docs[1].text, "Plant tulips.");

        // Container links (scanned first), then relative `#<prefix>` links; never its own.
        assert_eq!(ex.delta_sites, ["AmcVD92D3U".to_owned(), other_prefix]);
        let ids: Vec<_> = ex
            .discovered
            .iter()
            .map(|d| (d.id.as_str(), d.candidate))
            .collect();
        assert_eq!(ids, [(CONTAINER_ID, false), (river, false)]);
        assert_eq!(ex.code_links, ["https://github.com/owner/garden"]);

        // Under a known retired generation the id differs, and so must the code hash given.
        assert!(extract_site(&id, &KNOWN_SITE_CODE_HASHES_B58[1], &state).is_err());
        // Another owner's state at this id, or a forged page, does not verify.
        let (_, foreign) = site_fixture(&other, &[(1, "Home", "x")]);
        assert!(extract_site(&id, &current_hash(), &foreign).is_err());
        let mut st: SiteState = ciborium::de::from_reader(state.as_slice()).unwrap();
        st.pages.get_mut(&2).unwrap().content = "forged".into();
        let mut forged = Vec::new();
        ciborium::ser::into_writer(&st, &mut forged).unwrap();
        assert!(extract_site(&id, &current_hash(), &forged).is_err());
        assert!(extract_site(&id, &current_hash(), b"garbage").is_err());

        // A deleted page is gone; an empty or unclaimed state gives nothing.
        let mut st: SiteState = ciborium::de::from_reader(state.as_slice()).unwrap();
        st.delete_page(
            &SignedPageDeletion::new(2, 1, &owner),
            &owner.verifying_key(),
        )
        .unwrap();
        let mut deleted = Vec::new();
        ciborium::ser::into_writer(&st, &mut deleted).unwrap();
        assert_eq!(
            extract_site(&id, &current_hash(), &deleted)
                .unwrap()
                .docs
                .len(),
            1
        );
        assert_eq!(
            extract_site(&id, &current_hash(), &[]).unwrap(),
            Extracted::default()
        );
        let mut empty = Vec::new();
        ciborium::ser::into_writer(&SiteState::default(), &mut empty).unwrap();
        assert_eq!(
            extract_site(&id, &current_hash(), &empty).unwrap(),
            Extracted::default()
        );
    }

    /// Live: resolve Delta's pointer, find a Delta site through Atlas (pointer + index),
    /// GET it and extract it (4 GETs).
    /// `cargo test -p clover-crawl delta_live -- --ignored --nocapture`
    #[cfg(test)]
    #[tokio::test]
    #[ignore]
    async fn delta_live() {
        use crate::atlas;
        let node = clover_crawl::node::Node::new(
            clover_crawl::node::DEFAULT_URL,
            1,
            std::time::Duration::from_secs(60),
        );
        let hash = match node.get(SITE_POINTER_ID, false).await.unwrap() {
            Some(pointer) => {
                let r =
                    resolve_site_pointer(&pointer.state, PointerFloor::never_resolved()).unwrap();
                let hash = bs58::encode(r.code_hash).into_string();
                println!(
                    "pointer v{} -> site code hash {hash} (known: {})",
                    r.version,
                    KNOWN_SITE_CODE_HASHES_B58.contains(&hash)
                );
                hash
            }
            None => {
                println!("pointer not found; using the pinned site code hash");
                current_hash()
            }
        };

        let ap = node
            .get(atlas::INDEX_POINTER_ID, false)
            .await
            .unwrap()
            .expect("Atlas pointer not found");
        let index_id = atlas::resolve_index_pointer(&ap.state, PointerFloor::never_resolved())
            .unwrap()
            .index_id;
        let index = node
            .get(&index_id, false)
            .await
            .unwrap()
            .expect("Atlas index not found")
            .state;
        let index = atlas::read_index(&index).unwrap();
        println!(
            "Atlas lists {} Delta sites: {:?}",
            index.delta_sites.len(),
            index.delta_sites
        );
        let prefix = index
            .delta_sites
            .first()
            .expect("Atlas lists no Delta site");

        let id = site_id(prefix, &hash).unwrap();
        let fetched = node
            .get(&id, false)
            .await
            .unwrap()
            .expect("Delta site not found under the current hash");
        let ex = extract_site(&id, &hash, &fetched.state).unwrap();
        let st: SiteState = ciborium::de::from_reader(fetched.state.as_slice()).unwrap();
        println!(
            "site {prefix} = {id}: {:?}, {} bytes, {} docs, {} links, {} Delta site links",
            st.config.config.name,
            fetched.state.len(),
            ex.docs.len(),
            ex.discovered.len(),
            ex.delta_sites.len()
        );
        for d in &ex.docs {
            println!("  {:?} {} ({} chars)", d.title, d.link, d.text.len());
        }
    }
}

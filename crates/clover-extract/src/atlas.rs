//! Atlas (<https://github.com/freenet/atlas>): a curated, root-signed discovery index.
//!
//! Nothing is indexed: entry titles and snippets are Atlas's own (often LLM-written)
//! descriptions and are not ours to republish. Every entry's contract id is followed,
//! `app:<slug>/<resource>` locators are resolved to the app's container through the
//! root-signed app registry in the same state, River rooms are handed to the River
//! extractor as owner keys, Delta sites to the Delta extractor as site prefixes, and
//! code-host URLs carried by an entry become sources.
//!
//! The index contract re-keys on every change to Atlas's `common/` or contract, so its
//! id is never pinned: it is resolved through Atlas's signed pointer record
//! (freenet-migrate pointer contract, `atlas.index-contract`) and derived from the
//! pointed-at code hash plus the index params `root_vk ‖ "default"`.

use anyhow::{Context, Result, anyhow, bail};
use atlas_common::{IndexParams, IndexState, Locator};
use ed25519_dalek::VerifyingKey;
use freenet_migrate::contract_id_from_code_hash_b58;
use freenet_migrate::pointer::{PointerFloor, PointerOutcome, PointerResolver};
use freenet_stdlib::prelude::Parameters;

use super::links::{is_contract_id, normalize_code_url};
use super::{Discovered, Extracted, delta};

/// Atlas's root verifying key (hex), the trust anchor for the pointer, the index's
/// `key_auth` and its app registry. From Atlas's `FREENET.md`; it is also the owner key
/// Atlas's web container `771DvtPM…` derives from.
pub const ATLAS_ROOT_VK_HEX: &str =
    "430b530d2089c82db23df0b6f01e3f7d04069714ad8ee48e3732280f6f31e9f8";
/// `app_id` of the pointer naming the index contract's current code hash.
pub const INDEX_POINTER_APP_ID: &str = "atlas.index-contract";
/// Pointer contract id for [`INDEX_POINTER_APP_ID`] (Atlas `FREENET.md`); derived and
/// checked in tests.
pub const INDEX_POINTER_ID: &str = "BwsKx5iDhjBJGDNAPtZbbC9f6twDAUrnb2Yh1D6Wng2K";
/// Slug of the main index (the index params are `root_vk ‖ slug`).
pub const INDEX_SLUG: &str = "default";
/// Code hashes of retired index generations, newest first (Atlas
/// `cli/legacy_contracts.toml` at the pinned commit). Their states are frozen snapshots.
pub const LEGACY_INDEX_CODE_HASHES: [&str; 4] = [
    "EMp9LZM2awHm7QeG6CsKGDNVfmgHehBTSht6RE2uDvhD",
    "4oYXG4CMegsqQ2Hn1vXfkcnCpTnMTfeyTUTWgTabbBAA",
    "C6vpLoy2sdzbw9crd9wiAtUJQdeofN4NrANbqAGcLGTU",
    "GDt9A4DteAP6SYPmFXzoTScQuPfwufMaoZxxJaDDB1Yt",
];
/// App slug of River in Atlas's registry; its resource is the room owner's verifying key.
pub const RIVER_APP: &str = "river";

/// A code-host repo an Atlas entry names for a contract.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AtlasSource {
    pub contract_id: String,
    /// Normalized by [`normalize_code_url`].
    pub repo_url: String,
}

/// An `app:<app>/<resource><path>` locator and where the registry sends it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppResource {
    pub app: String,
    pub resource: String,
    pub path: String,
    /// The app's current container id; `None` when the app is not in the registry.
    pub container_id: Option<String>,
    /// Path under the container (`AppRecord::resolve`), e.g. `/#<resource><path>`.
    pub suffix: Option<String>,
}

/// A public River room listed in Atlas.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RiverRoom {
    /// Room owner verifying key, base58 (32 bytes).
    pub owner_vk: String,
}

/// Everything read from one index state.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct AtlasIndex {
    /// No docs; `discovered` holds entry and app-container ids (never candidates).
    pub extracted: Extracted,
    pub sources: Vec<AtlasSource>,
    pub app_resources: Vec<AppResource>,
    pub rooms: Vec<RiverRoom>,
    /// Prefixes of the Delta sites listed (`app:delta/<prefix>`).
    pub delta_sites: Vec<String>,
}

/// The index contract named by a verified pointer record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedIndex {
    pub index_id: String,
    /// Pointer version; persist with `code_hash` as the next anti-rollback floor
    /// (`PointerFloor::at(version, code_hash)`).
    pub version: u32,
    pub code_hash: [u8; 32],
}

fn root_vk() -> VerifyingKey {
    let bytes: [u8; 32] = hex::decode(ATLAS_ROOT_VK_HEX).unwrap().try_into().unwrap();
    VerifyingKey::from_bytes(&bytes).unwrap()
}

/// The index contract's params: `root_vk ‖ "default"`.
pub fn index_params() -> IndexParams {
    IndexParams {
        root_vk: root_vk(),
        slug: INDEX_SLUG.to_owned(),
    }
}

fn resolver(floor: PointerFloor) -> PointerResolver {
    PointerResolver::new(&root_vk(), INDEX_POINTER_APP_ID.as_bytes(), floor)
        .expect("Atlas root key and app id are valid pointer params")
}

/// Pointer contract id derived from the root key and app id.
pub fn index_pointer_id() -> String {
    resolver(PointerFloor::never_resolved())
        .pointer_id()
        .to_string()
}

/// Verifies the pointer contract's state against Atlas's root key and `floor` (use
/// `PointerFloor::never_resolved()` when nothing was persisted) and derives the current
/// index contract id. Withdrawn, stale, competing or empty records are errors.
pub fn resolve_index_pointer(pointer_state: &[u8], floor: PointerFloor) -> Result<ResolvedIndex> {
    let mut r = resolver(floor);
    let id = r.pointer_id();
    r.next_action();
    if !r.on_response(id, pointer_state) {
        bail!("Atlas pointer resolver refused the response");
    }
    let outcome = r
        .take_outcome()
        .ok_or_else(|| anyhow!("Atlas pointer resolver produced no outcome"))?
        .map_err(|e| anyhow!("Atlas index pointer {id}: {e}"))?;
    let resolved = match &outcome {
        PointerOutcome::Resolved(p) | PointerOutcome::Unchanged(p) => *p,
        other => bail!("Atlas index pointer {id} did not resolve: {other:?}"),
    };
    let params = Parameters::from(index_params().to_bytes());
    Ok(ResolvedIndex {
        index_id: resolved.contract_id(&params).to_string(),
        version: resolved.version(),
        code_hash: resolved.code_hash(),
    })
}

/// Index ids of the retired generations, newest first.
pub fn legacy_index_ids() -> Vec<String> {
    let params = Parameters::from(index_params().to_bytes());
    LEGACY_INDEX_CODE_HASHES
        .iter()
        .map(|h| {
            contract_id_from_code_hash_b58(h, &params)
                .expect("valid legacy code hash")
                .to_string()
        })
        .collect()
}

/// Entry and app-container ids plus repo sources of an index state.
pub fn extract_index(state: &[u8]) -> Result<(Extracted, Vec<AtlasSource>)> {
    let index = read_index(state)?;
    Ok((index.extracted, index.sources))
}

/// Decodes the index state (CBOR `IndexState`), verifies it against Atlas's root key
/// (key_auth, every record signature, the app registry) and collects what it links to.
pub fn read_index(state: &[u8]) -> Result<AtlasIndex> {
    read_index_for(state, &index_params())
}

fn read_index_for(state: &[u8], params: &IndexParams) -> Result<AtlasIndex> {
    let st: IndexState = ciborium::de::from_reader(state).context("decoding Atlas index state")?;
    st.verify(params)
        .map_err(|e| anyhow!("Atlas index state does not verify: {e}"))?;

    let mut out = AtlasIndex::default();
    let mut discover = |id: &str| {
        if !out.extracted.discovered.iter().any(|d| d.id == id) {
            out.extracted.discovered.push(Discovered {
                id: id.to_owned(),
                candidate: false,
            });
        }
    };
    let registry = st.apps.as_ref();
    if let Some(reg) = registry {
        for app in reg.body.apps.values() {
            discover(&app.contract_id);
        }
    }
    let mut sources = Vec::new();
    let mut app_resources = Vec::new();
    let mut rooms = Vec::new();
    let mut delta_sites = Vec::new();
    for entry in st.live_entries() {
        let subject = entry.subject_id.as_str();
        match &entry.locator {
            Locator::Freenet { contract_id, .. } => {
                if !is_contract_id(contract_id) {
                    bail!("Atlas entry {subject}: locator id {contract_id:?} is not a contract id");
                }
                discover(contract_id);
                // Atlas has no source field: an `ext` value that is a code-host URL counts.
                let repos = entry
                    .ext
                    .iter()
                    .flat_map(|ext| ext.values())
                    .filter(|v| v.starts_with("https://") || v.starts_with("http://"))
                    .filter_map(|v| normalize_code_url(v));
                for repo_url in repos {
                    let source = AtlasSource {
                        contract_id: contract_id.clone(),
                        repo_url,
                    };
                    if !sources.contains(&source) {
                        sources.push(source);
                    }
                }
            }
            Locator::External { .. } => {}
            Locator::AppResource {
                app,
                resource,
                path,
            } => {
                let record = registry.and_then(|r| r.get(app));
                if app == RIVER_APP {
                    if !is_contract_id(resource) {
                        bail!(
                            "Atlas entry {subject}: River resource {resource:?} is not a 32-byte owner key"
                        );
                    }
                    let room = RiverRoom {
                        owner_vk: resource.clone(),
                    };
                    if !rooms.contains(&room) {
                        rooms.push(room);
                    }
                }
                if app == delta::ATLAS_APP {
                    if !delta::is_prefix(resource) {
                        bail!(
                            "Atlas entry {subject}: Delta resource {resource:?} is not a site prefix"
                        );
                    }
                    if !delta_sites.contains(resource) {
                        delta_sites.push(resource.clone());
                    }
                }
                app_resources.push(AppResource {
                    app: app.clone(),
                    resource: resource.clone(),
                    path: path.clone(),
                    container_id: record.map(|r| r.contract_id.clone()),
                    suffix: record.map(|r| r.resolve(resource, path)),
                });
            }
        }
    }
    out.sources = sources;
    out.app_resources = app_resources;
    out.rooms = rooms;
    out.delta_sites = delta_sites;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use atlas_common::{
        AppRecord, AppRegistry, AppRegistryBody, IndexEntry, KeyAuth, KeyAuthBody, Kind,
        RecordBody, SignedRecord, SubjectId, Tombstone, sign,
    };
    use ed25519_dalek::SigningKey;

    use super::*;

    /// Atlas `pointer-records.toml` at the pinned commit.
    const POINTER_STATE_HEX: &str = "00000001ee6713f87a43f870f8c697f1749b4e367cb3dd2d5affb9d7a51cd27dce12647ba12555d602e821fb61fd06984ad31fe76d3bb794683937278450097fc5957f8ca7af237c8c3bc2223222810fb15bb5fe51c1cd74d3175e6ac67b9cd767b82c0e";
    /// Index id the live pointer resolved to on 2026-11-30.
    const INDEX_ID: &str = "2fX8DTqY59Gi4DhUNUF5WuoKwk9vDQStM4ibaP5wqqCt";

    const SITE: &str = "E4m5WbaC4cdbpDjL82WfYUnrM9iMnfaaN8Tsn7UHPMjZ";
    const GONE: &str = "CaK7kGohya2cLhoXQTLgBsrjDVLZKszD6ktexjRSaXCf";
    const DELTA: &str = "EqJ5YpEEV3XLqEvKWLQHFhGAac2qXzSUoE6k2zbdnXBr";
    const RIVER: &str = "raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv";
    const OWNER: &str = "4uNUKFzZQCnzo4K2ecZ16cMsYEEfoaRS35z6exEsbvm4";

    #[test]
    fn pointer() {
        assert_eq!(index_pointer_id(), INDEX_POINTER_ID);
        let state = hex::decode(POINTER_STATE_HEX).unwrap();
        let r = resolve_index_pointer(&state, PointerFloor::never_resolved()).unwrap();
        assert_eq!(r.version, 1);
        assert_eq!(hex::encode(r.code_hash), &POINTER_STATE_HEX[8..72]);
        assert_eq!(r.index_id, INDEX_ID);

        let mut bad = state.clone();
        bad[10] ^= 1;
        assert!(resolve_index_pointer(&bad, PointerFloor::never_resolved()).is_err());
        assert!(resolve_index_pointer(&[], PointerFloor::never_resolved()).is_err());
        let newer = PointerFloor::at(2, r.code_hash).unwrap();
        assert!(resolve_index_pointer(&state, newer).is_err());

        let legacy = legacy_index_ids();
        assert_eq!(legacy.len(), 4);
        assert!(!legacy.contains(&r.index_id));
    }

    fn entry(n: u8, locator: Locator, ext: Option<BTreeMap<String, String>>) -> RecordBody {
        RecordBody::Live(IndexEntry {
            subject_id: SubjectId::parse(&bs58::encode([n; 9]).into_string()).unwrap(),
            version: 1,
            kind: Kind::new(Kind::SITE),
            title: format!("entry {n}"),
            snippet: String::new(),
            tags: vec![],
            locator,
            featured: false,
            added_at: 0,
            class: None,
            verified: None,
            ext,
        })
    }

    /// A state signed like Atlas's: the root key authorizes an online key that signs records.
    fn fixture(root: &SigningKey) -> (Vec<u8>, IndexParams) {
        let online = SigningKey::from_bytes(&[2; 32]);
        let params = IndexParams {
            root_vk: root.verifying_key(),
            slug: INDEX_SLUG.to_owned(),
        };
        let ka = KeyAuthBody {
            version: 1,
            authorized: vec![online.verifying_key()],
        };
        let mut st = IndexState::initialized(KeyAuth {
            sig: sign(&ka, root),
            body: ka,
        });
        let app = |id: &str, template: &str| AppRecord {
            contract_id: id.to_owned(),
            name: "App".to_owned(),
            link_template: template.to_owned(),
        };
        let body = AppRegistryBody {
            version: 1,
            index_slug: INDEX_SLUG.to_owned(),
            apps: BTreeMap::from([
                ("delta".to_owned(), app(DELTA, "/#{resource}{path}")),
                ("river".to_owned(), app(RIVER, "/?room={resource}{path}")),
            ]),
        };
        st.apps = Some(AppRegistry {
            sig: sign(&body, root),
            body,
        });
        let ext = |v: &str| Some(BTreeMap::from([("src".to_owned(), v.to_owned())]));
        let freenet = |id: &str, path: &str| Locator::Freenet {
            contract_id: id.to_owned(),
            path: path.to_owned(),
        };
        let app_res = |app: &str, resource: &str, path: &str| Locator::AppResource {
            app: app.to_owned(),
            resource: resource.to_owned(),
            path: path.to_owned(),
        };
        let gone = entry(4, freenet(GONE, ""), None);
        let bodies = [
            entry(
                1,
                freenet(SITE, "/index.html"),
                ext("https://GitHub.com/Owner/Repo.git"),
            ),
            entry(2, freenet(SITE, "/other.html"), ext("owner/repo2")),
            entry(
                3,
                Locator::External {
                    url: "https://github.com/x/y".to_owned(),
                },
                None,
            ),
            RecordBody::Tomb(Tombstone {
                subject_id: gone.subject_id().clone(),
                version: 2,
            }),
            entry(5, app_res("delta", "CRAJo2T4Hr", "/page"), None),
            entry(6, app_res("river", OWNER, ""), None),
            entry(7, app_res("unknown", "abc", ""), None),
        ];
        for body in bodies {
            let rec = SignedRecord {
                sig: sign(&body, &online),
                by: online.verifying_key(),
                body,
            };
            st.records.insert(rec.body.subject_id().clone(), rec);
        }
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&st, &mut bytes).unwrap();
        (bytes, params)
    }

    #[test]
    fn index() {
        let root = SigningKey::from_bytes(&[1; 32]);
        let (state, params) = fixture(&root);
        let index = read_index_for(&state, &params).unwrap();
        let ids: Vec<_> = index
            .extracted
            .discovered
            .iter()
            .map(|d| (d.id.as_str(), d.candidate))
            .collect();
        // Registry containers first, then entries; tombstones and externals contribute nothing.
        assert_eq!(ids, [(DELTA, false), (RIVER, false), (SITE, false)]);
        assert!(index.extracted.docs.is_empty());
        // Only full URLs count, not npm-style `owner/repo` shorthands.
        assert_eq!(
            index.sources,
            [AtlasSource {
                contract_id: SITE.to_owned(),
                repo_url: "https://github.com/owner/repo".to_owned()
            }]
        );
        assert_eq!(
            index.rooms,
            [RiverRoom {
                owner_vk: OWNER.to_owned()
            }]
        );
        assert_eq!(index.delta_sites, ["CRAJo2T4Hr"]);
        let river_suffix = format!("/?room={OWNER}");
        let mapped: Vec<_> = index
            .app_resources
            .iter()
            .map(|r| {
                (
                    r.app.as_str(),
                    r.resource.as_str(),
                    r.container_id.as_deref(),
                    r.suffix.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            mapped,
            [
                (
                    "delta",
                    "CRAJo2T4Hr",
                    Some(DELTA),
                    Some("/#CRAJo2T4Hr/page")
                ),
                ("river", OWNER, Some(RIVER), Some(river_suffix.as_str())),
                ("unknown", "abc", None, None),
            ]
        );

        // The public entry point verifies against Atlas's root key, which did not sign this.
        assert!(extract_index(&state).is_err());
        let other = SigningKey::from_bytes(&[9; 32]).verifying_key();
        assert!(
            read_index_for(
                &state,
                &IndexParams {
                    root_vk: other,
                    slug: INDEX_SLUG.to_owned()
                }
            )
            .is_err()
        );
        assert!(
            read_index_for(
                &state,
                &IndexParams {
                    root_vk: params.root_vk,
                    slug: "staging".to_owned()
                }
            )
            .is_err()
        );
        assert!(read_index_for(b"garbage", &params).is_err());
    }

    /// Live: resolve the pointer and GET the index (2 GETs).
    /// `cargo test -p clover-crawl atlas_live -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn atlas_live() {
        let node = clover_crawl::node::Node::new(
            clover_crawl::node::DEFAULT_URL,
            1,
            std::time::Duration::from_secs(60),
        );
        let pointer = node
            .get(INDEX_POINTER_ID, false)
            .await
            .unwrap()
            .expect("pointer not found");
        let resolved =
            resolve_index_pointer(&pointer.state, PointerFloor::never_resolved()).unwrap();
        println!(
            "pointer v{} -> index {}",
            resolved.version, resolved.index_id
        );
        let state = node
            .get(&resolved.index_id, false)
            .await
            .unwrap()
            .expect("index not found")
            .state;
        let st: IndexState = ciborium::de::from_reader(state.as_slice()).unwrap();
        let index = read_index(&state).unwrap();
        println!(
            "{} bytes, {} live entries, {} discovered, {} repo sources, {} app resources ({} unresolved), {} rooms",
            state.len(),
            st.live_entries().count(),
            index.extracted.discovered.len(),
            index.sources.len(),
            index.app_resources.len(),
            index
                .app_resources
                .iter()
                .filter(|r| r.container_id.is_none())
                .count(),
            index.rooms.len()
        );
        println!("  {} Delta sites", index.delta_sites.len());
        for d in index.extracted.discovered.iter().take(5) {
            println!("  discovered {}", d.id);
        }
        for r in &index.rooms {
            println!("  room owner {}", r.owner_vk);
        }
    }
}

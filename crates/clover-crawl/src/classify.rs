//! Picks the extractor for a contract: pointer ids, then known code hashes, then state
//! layout, then the app map (code shipped inside a known site's archive).

use std::sync::LazyLock;

use anyhow::{Result, bail};

use crate::extract::calliope::{self, CalliopeKind};
use crate::extract::freebird::{self, FreebirdKind};
use crate::extract::pixie::{self, PixieKind};
use crate::extract::radica::{self, RadicaKind};
use crate::extract::{asocial, atlas, delta, freenames, river, website};
use crate::store::App;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// River's `river.room-contract` pointer record ([`river::ROOM_POINTER_ID`]).
    RiverPointer,
    /// Atlas's `atlas.index-contract` pointer record ([`atlas::INDEX_POINTER_ID`]).
    AtlasPointer,
    /// Delta's `delta.site-contract` pointer record ([`delta::SITE_POINTER_ID`]).
    DeltaPointer,
    Website,
    /// Code hash in the app map: attributed to the app at `site_id`, labelled `label`.
    AppOwned {
        site_id: String,
        label: String,
    },
    FreenamesRegistry,
    FreenamesZone,
    Freebird(FreebirdKind),
    Radica(RadicaKind),
    Calliope(CalliopeKind),
    Pixie(PixieKind),
    /// An asocial record store (one code hash; which store comes from the parameters).
    Asocial,
    RiverRoom,
    AtlasIndex,
    DeltaSite,
    Unknown,
}

pub const RIVER_POINTER: &str = "river-pointer";
pub const ATLAS_POINTER: &str = "atlas-pointer";
pub const DELTA_POINTER: &str = "delta-pointer";
pub const WEBSITE: &str = "website";
pub const APP_OWNED: &str = "app-owned";
pub const FREENAMES_REGISTRY: &str = "freenames-registry";
pub const FREENAMES_ZONE: &str = "freenames-zone";
pub const FREEBIRD_DIRECTORY: &str = "freebird-directory";
pub const FREEBIRD_FEED: &str = "freebird-feed";
pub const FREEBIRD_INBOX: &str = "freebird-inbox";
pub const RADICA_FEED: &str = "radica-feed";
pub const RADICA_LOG: &str = "radica-log";
pub const RADICA_MEDIA: &str = "radica-media";
pub const CALLIOPE_BOARD: &str = "calliope-board";
pub const CALLIOPE_THREAD: &str = "calliope-thread";
pub const CALLIOPE_BLOB: &str = "calliope-blob";
pub const PIXIE_IMAGE: &str = "pixie-image";
pub const PIXIE_SEALED: &str = "pixie-sealed";
pub const PIXIE_ALBUM: &str = "pixie-album";
pub const ASOCIAL_STORE: &str = "asocial-store";
pub const RIVER_ROOM: &str = "river-room";
pub const ATLAS_INDEX: &str = "atlas-index";
pub const DELTA_SITE: &str = "delta-site";
pub const UNKNOWN: &str = "unknown";

/// Version of classification ([`classify`] and the code hashes it checks against). Bump
/// when classification changes (a new kind, a new known code hash, a changed rule): every
/// processed contract is then re-classified and re-extracted from its stored state and
/// parameters, with no network GET (DESIGN.md §3, "Processor versions").
pub const CLASSIFY_VERSION: u32 = 7;

// One version per extractor kind, below. Each covers the extractor module and its part of
// `Crawler::extract` / `Crawler::apply` (crawl.rs); `extract/links.rs` and the link
// resolution at the end of `Crawler::extract` are shared, so a change there means bumping
// every kind it affects. Contracts processed at another version are re-extracted from their
// stored state and parameters, with no network GET.

/// River's pointer record (`river::room_code_hash_from_pointer`). Bump when this
/// extractor's output changes.
pub const RIVER_POINTER_VERSION: u32 = 1;
/// Atlas's pointer record (`atlas::resolve_index_pointer`). Bump when this extractor's
/// output changes.
pub const ATLAS_POINTER_VERSION: u32 = 1;
/// Delta's pointer record (`delta::resolve_site_pointer`). Bump when this extractor's
/// output changes.
pub const DELTA_POINTER_VERSION: u32 = 1;
/// `extract/website.rs`. Bump when this extractor's output changes.
pub const WEBSITE_VERSION: u32 = 2;
/// `extract/generic.rs` (app-owned contracts). Bump when this extractor's output changes.
pub const APP_OWNED_VERSION: u32 = 1;
/// `freenames::extract_registry`. Bump when this extractor's output changes.
pub const FREENAMES_REGISTRY_VERSION: u32 = 1;
/// `freenames::extract_zone` and the zone labels. Bump when this extractor's output changes.
pub const FREENAMES_ZONE_VERSION: u32 = 1;
/// `freebird::extract_directory`. Bump when this extractor's output changes.
pub const FREEBIRD_DIRECTORY_VERSION: u32 = 1;
/// `freebird::extract_feed`. Bump when this extractor's output changes.
pub const FREEBIRD_FEED_VERSION: u32 = 1;
/// `freebird::extract_inbox`. Bump when this extractor's output changes.
pub const FREEBIRD_INBOX_VERSION: u32 = 1;
/// `radica::extract_feed`. Bump when this extractor's output changes.
pub const RADICA_FEED_VERSION: u32 = 2;
/// `radica::extract_log`. Bump when this extractor's output changes.
pub const RADICA_LOG_VERSION: u32 = 1;
/// Radica post images: no docs. Bump when this extractor's output changes.
pub const RADICA_MEDIA_VERSION: u32 = 1;
/// `calliope::extract_board` and its NSFW marking. Bump when this extractor's output changes.
pub const CALLIOPE_BOARD_VERSION: u32 = 1;
/// `calliope::extract_thread` and its NSFW marking. Bump when this extractor's output changes.
pub const CALLIOPE_THREAD_VERSION: u32 = 1;
/// Calliope images: nothing. Bump when this extractor's output changes.
pub const CALLIOPE_BLOB_VERSION: u32 = 1;
/// `pixie::extract_image`. Bump when this extractor's output changes.
pub const PIXIE_IMAGE_VERSION: u32 = 1;
/// Pixie encrypted images: nothing. Bump when this extractor's output changes.
pub const PIXIE_SEALED_VERSION: u32 = 1;
/// `pixie::extract_album`. Bump when this extractor's output changes.
pub const PIXIE_ALBUM_VERSION: u32 = 1;
/// `extract/asocial.rs`. Bump when this extractor's output changes.
pub const ASOCIAL_STORE_VERSION: u32 = 1;
/// `river::extract_room`. Bump when this extractor's output changes.
pub const RIVER_ROOM_VERSION: u32 = 1;
/// `atlas::read_index` and `Crawler::atlas_index`. Bump when this extractor's output
/// changes.
pub const ATLAS_INDEX_VERSION: u32 = 1;
/// `delta::extract_site`. Bump when this extractor's output changes.
pub const DELTA_SITE_VERSION: u32 = 1;
/// `extract/unknown.rs`. Bump when this extractor's output changes.
pub const UNKNOWN_VERSION: u32 = 1;

/// Every kind's stored name.
pub const KIND_NAMES: [&str; 24] = [
    RIVER_POINTER,
    ATLAS_POINTER,
    DELTA_POINTER,
    WEBSITE,
    APP_OWNED,
    FREENAMES_REGISTRY,
    FREENAMES_ZONE,
    FREEBIRD_DIRECTORY,
    FREEBIRD_FEED,
    FREEBIRD_INBOX,
    RADICA_FEED,
    RADICA_LOG,
    RADICA_MEDIA,
    CALLIOPE_BOARD,
    CALLIOPE_THREAD,
    CALLIOPE_BLOB,
    PIXIE_IMAGE,
    PIXIE_SEALED,
    PIXIE_ALBUM,
    ASOCIAL_STORE,
    RIVER_ROOM,
    ATLAS_INDEX,
    DELTA_SITE,
    UNKNOWN,
];

/// The current extractor version of a kind, by its stored name.
pub fn extractor_version(kind: &str) -> Result<u32> {
    Ok(match kind {
        RIVER_POINTER => RIVER_POINTER_VERSION,
        ATLAS_POINTER => ATLAS_POINTER_VERSION,
        DELTA_POINTER => DELTA_POINTER_VERSION,
        WEBSITE => WEBSITE_VERSION,
        APP_OWNED => APP_OWNED_VERSION,
        FREENAMES_REGISTRY => FREENAMES_REGISTRY_VERSION,
        FREENAMES_ZONE => FREENAMES_ZONE_VERSION,
        FREEBIRD_DIRECTORY => FREEBIRD_DIRECTORY_VERSION,
        FREEBIRD_FEED => FREEBIRD_FEED_VERSION,
        FREEBIRD_INBOX => FREEBIRD_INBOX_VERSION,
        RADICA_FEED => RADICA_FEED_VERSION,
        RADICA_LOG => RADICA_LOG_VERSION,
        RADICA_MEDIA => RADICA_MEDIA_VERSION,
        CALLIOPE_BOARD => CALLIOPE_BOARD_VERSION,
        CALLIOPE_THREAD => CALLIOPE_THREAD_VERSION,
        CALLIOPE_BLOB => CALLIOPE_BLOB_VERSION,
        PIXIE_IMAGE => PIXIE_IMAGE_VERSION,
        PIXIE_SEALED => PIXIE_SEALED_VERSION,
        PIXIE_ALBUM => PIXIE_ALBUM_VERSION,
        ASOCIAL_STORE => ASOCIAL_STORE_VERSION,
        RIVER_ROOM => RIVER_ROOM_VERSION,
        ATLAS_INDEX => ATLAS_INDEX_VERSION,
        DELTA_SITE => DELTA_SITE_VERSION,
        UNKNOWN => UNKNOWN_VERSION,
        other => bail!("unknown contract kind {other:?}"),
    })
}

/// The processor versions a run records and compares against: the constants above (tests
/// bump them).
#[derive(Debug, Clone, Copy)]
pub struct Versions {
    pub classify: u32,
    pub extractor: fn(&str) -> Result<u32>,
}

impl Versions {
    pub const CURRENT: Versions = Versions {
        classify: CLASSIFY_VERSION,
        extractor: extractor_version,
    };

    /// Whether processed data recorded at these versions for a contract of kind `kind` is
    /// outdated.
    pub fn outdated(&self, kind: &str, classify: u32, extractor: u32) -> Result<bool> {
        Ok(classify != self.classify || extractor != (self.extractor)(kind)?)
    }
}

impl Kind {
    /// The name stored in `contracts.kind`.
    pub fn name(&self) -> &'static str {
        match self {
            Kind::RiverPointer => RIVER_POINTER,
            Kind::AtlasPointer => ATLAS_POINTER,
            Kind::DeltaPointer => DELTA_POINTER,
            Kind::Website => WEBSITE,
            Kind::AppOwned { .. } => APP_OWNED,
            Kind::FreenamesRegistry => FREENAMES_REGISTRY,
            Kind::FreenamesZone => FREENAMES_ZONE,
            Kind::Freebird(FreebirdKind::Directory(_)) => FREEBIRD_DIRECTORY,
            Kind::Freebird(FreebirdKind::Feed(_)) => FREEBIRD_FEED,
            Kind::Freebird(FreebirdKind::Inbox(_)) => FREEBIRD_INBOX,
            Kind::Radica(RadicaKind::Feed) => RADICA_FEED,
            Kind::Radica(RadicaKind::Log) => RADICA_LOG,
            Kind::Radica(RadicaKind::Media) => RADICA_MEDIA,
            Kind::Calliope(CalliopeKind::Board) => CALLIOPE_BOARD,
            Kind::Calliope(CalliopeKind::Thread) => CALLIOPE_THREAD,
            Kind::Calliope(CalliopeKind::Blob) => CALLIOPE_BLOB,
            Kind::Pixie(PixieKind::Image) => PIXIE_IMAGE,
            Kind::Pixie(PixieKind::Sealed) => PIXIE_SEALED,
            Kind::Pixie(PixieKind::Album) => PIXIE_ALBUM,
            Kind::Asocial => ASOCIAL_STORE,
            Kind::RiverRoom => RIVER_ROOM,
            Kind::AtlasIndex => ATLAS_INDEX,
            Kind::DeltaSite => DELTA_SITE,
            Kind::Unknown => UNKNOWN,
        }
    }

    pub fn is_pointer(&self) -> bool {
        matches!(
            self,
            Kind::RiverPointer | Kind::AtlasPointer | Kind::DeltaPointer
        )
    }
}

/// The pointer kind of a contract id, if it is one of the pointers the crawler resolves.
pub fn pointer_kind(id: &str) -> Option<Kind> {
    if id == river::ROOM_POINTER_ID {
        Some(Kind::RiverPointer)
    } else if id == atlas::INDEX_POINTER_ID {
        Some(Kind::AtlasPointer)
    } else if id == delta::SITE_POINTER_ID {
        Some(Kind::DeltaPointer)
    } else {
        None
    }
}

/// Base58 form (as `ContractKey::encoded_code_hash` gives it) of a hex code hash.
fn base58_of_hex(hex_hash: &str) -> String {
    bs58::encode(hex::decode(hex_hash).expect("code hash constant is hex")).into_string()
}

pub static REGISTRY_CODE_HASH: LazyLock<String> =
    LazyLock::new(|| base58_of_hex(freenames::REGISTRY_CODE_HASH));
pub static ZONE_CODE_HASH: LazyLock<String> =
    LazyLock::new(|| base58_of_hex(freenames::ZONE_CODE_HASH));
static RIVER_LEGACY_ROOM_CODE_HASHES: LazyLock<Vec<String>> =
    LazyLock::new(river::legacy_room_code_hashes);

/// Code hashes learnt from pointer records in this run (base58).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// The room contract code hash River's pointer names.
    pub river_room: Option<String>,
    /// The index contract code hash Atlas's pointer names.
    pub atlas_index: Option<String>,
    /// The site contract code hash Delta's pointer names.
    pub delta_site: Option<String>,
}

/// `app` looks the code hash up in the app map; it is only asked when nothing else matched.
pub fn classify(
    id: &str,
    code_hash: &str,
    state: &[u8],
    resolved: &Resolved,
    app: impl FnOnce() -> Result<Option<App>>,
) -> Result<Kind> {
    if let Some(kind) = pointer_kind(id) {
        return Ok(kind);
    }
    if code_hash == *REGISTRY_CODE_HASH {
        return Ok(Kind::FreenamesRegistry);
    }
    if code_hash == *ZONE_CODE_HASH {
        return Ok(Kind::FreenamesZone);
    }
    if let Some(kind) = freebird::kind_of(code_hash) {
        return Ok(Kind::Freebird(kind));
    }
    if let Some(kind) = radica::kind_of(code_hash) {
        return Ok(Kind::Radica(kind));
    }
    if let Some(kind) = calliope::kind_of(code_hash) {
        return Ok(Kind::Calliope(kind));
    }
    // Before the web container layout, which Pixie's images and albums share.
    if let Some(kind) = pixie::kind_of(code_hash) {
        return Ok(Kind::Pixie(kind));
    }
    if asocial::is_records(code_hash) {
        return Ok(Kind::Asocial);
    }
    if resolved.river_room.as_deref() == Some(code_hash)
        || RIVER_LEGACY_ROOM_CODE_HASHES.iter().any(|h| h == code_hash)
    {
        return Ok(Kind::RiverRoom);
    }
    if resolved.atlas_index.as_deref() == Some(code_hash)
        || atlas::LEGACY_INDEX_CODE_HASHES.contains(&code_hash)
    {
        return Ok(Kind::AtlasIndex);
    }
    if resolved.delta_site.as_deref() == Some(code_hash)
        || delta::KNOWN_SITE_CODE_HASHES_B58
            .iter()
            .any(|h| h == code_hash)
    {
        return Ok(Kind::DeltaSite);
    }
    // Layout before the app map: a site archive may well ship the web container's own wasm.
    if website::is_webapp(state) {
        return Ok(Kind::Website);
    }
    Ok(match app()? {
        Some(App { site_id, label }) => Kind::AppOwned { site_id, label },
        None => Kind::Unknown,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use freenet_stdlib::prelude::{ContractKey, Parameters};

    #[test]
    fn freenames_code_hashes_match_the_registry_id() {
        // The base58 code hash, used the way the node uses it, yields the registry id.
        let mut params = hex::decode(freenames::REGISTRY_ADMIN).unwrap();
        params.extend_from_slice(freenames::APP_PATH.as_bytes());
        let key = ContractKey::from_params(REGISTRY_CODE_HASH.as_str(), Parameters::from(params))
            .unwrap();
        assert_eq!(key.encoded_contract_id(), freenames::registry_id());
        assert_eq!(key.encoded_code_hash(), *REGISTRY_CODE_HASH);
    }

    #[test]
    fn order() {
        let none = || Ok(None);
        let app = || {
            Ok(Some(App {
                site_id: "S".into(),
                label: "app".into(),
            }))
        };
        let r = Resolved {
            river_room: Some("ROOM".into()),
            atlas_index: Some("INDEX".into()),
            delta_site: Some("SITE".into()),
        };
        let c = |id: &str, hash: &str, state: &[u8]| classify(id, hash, state, &r, app).unwrap();
        assert_eq!(c("X", &ZONE_CODE_HASH, b"{}"), Kind::FreenamesZone);
        assert_eq!(classify("X", "X", b"{}", &r, none).unwrap(), Kind::Unknown);
        assert_eq!(c("X", "X", b"{}").name(), APP_OWNED);
        let mut web = 0u64.to_be_bytes().to_vec();
        web.extend_from_slice(&0u64.to_be_bytes());
        assert_eq!(c("X", "X", &web), Kind::Website);

        assert_eq!(c(river::ROOM_POINTER_ID, "X", b""), Kind::RiverPointer);
        assert_eq!(c(atlas::INDEX_POINTER_ID, "X", b""), Kind::AtlasPointer);
        assert_eq!(c(delta::SITE_POINTER_ID, "X", b""), Kind::DeltaPointer);
        assert_eq!(c("X", "SITE", b""), Kind::DeltaSite);
        for hash in delta::KNOWN_SITE_CODE_HASHES_B58.iter() {
            assert_eq!(c("X", hash, &web), Kind::DeltaSite);
        }
        assert_eq!(c("X", "ROOM", b""), Kind::RiverRoom);
        let legacy = river::legacy_room_code_hashes();
        assert_eq!(c("X", &legacy[0], b""), Kind::RiverRoom);
        assert_eq!(c("X", "INDEX", b""), Kind::AtlasIndex);
        assert_eq!(
            c("X", atlas::LEGACY_INDEX_CODE_HASHES[0], b""),
            Kind::AtlasIndex
        );
        assert_eq!(c("X", &asocial::records_code_hash(), &web), Kind::Asocial);
        for (fb, hash) in freebird::code_hashes() {
            assert_eq!(c("X", &hash, &web), Kind::Freebird(fb));
        }
        for (k, hash) in radica::code_hashes() {
            assert_eq!(c("X", &hash, &web), Kind::Radica(k));
        }
        for (k, hash) in calliope::code_hashes() {
            assert_eq!(c("X", &hash, &web), Kind::Calliope(k));
        }
        for (k, hash) in pixie::code_hashes() {
            assert_eq!(c("X", &hash, &web), Kind::Pixie(k));
        }
        // Not resolved: the current hashes are unknown.
        let none_resolved = Resolved::default();
        assert_eq!(
            classify("X", "ROOM", b"", &none_resolved, || Ok(None)).unwrap(),
            Kind::Unknown
        );
    }
}

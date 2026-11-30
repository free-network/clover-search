//! Picks the extractor for a contract: pointer ids, then known code hashes, then state
//! layout, then the app map (code shipped inside a known site's archive).

use std::sync::LazyLock;

use anyhow::Result;

use crate::extract::freebird::{self, FreebirdKind};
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
pub const ASOCIAL_STORE: &str = "asocial-store";
pub const RIVER_ROOM: &str = "river-room";
pub const ATLAS_INDEX: &str = "atlas-index";
pub const DELTA_SITE: &str = "delta-site";
pub const UNKNOWN: &str = "unknown";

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
            Kind::Asocial => ASOCIAL_STORE,
            Kind::RiverRoom => RIVER_ROOM,
            Kind::AtlasIndex => ATLAS_INDEX,
            Kind::DeltaSite => DELTA_SITE,
            Kind::Unknown => UNKNOWN,
        }
    }

    pub fn is_pointer(&self) -> bool {
        matches!(self, Kind::RiverPointer | Kind::AtlasPointer | Kind::DeltaPointer)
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
        || delta::KNOWN_SITE_CODE_HASHES_B58.iter().any(|h| h == code_hash)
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
        // Not resolved: the current hashes are unknown.
        let none_resolved = Resolved::default();
        assert_eq!(
            classify("X", "ROOM", b"", &none_resolved, || Ok(None)).unwrap(),
            Kind::Unknown
        );
    }
}

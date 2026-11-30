//! Picks the extractor for a contract: known code hashes first, then state layout, then
//! the app map (code shipped inside a known site's archive).

use std::sync::LazyLock;

use anyhow::Result;

use crate::extract::{freenames, website};
use crate::store::App;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Website,
    /// Code hash in the app map: attributed to the app at `site_id`, labelled `label`.
    AppOwned {
        site_id: String,
        label: String,
    },
    FreenamesRegistry,
    FreenamesZone,
    Unknown,
}

pub const WEBSITE: &str = "website";
pub const APP_OWNED: &str = "app-owned";
pub const FREENAMES_REGISTRY: &str = "freenames-registry";
pub const FREENAMES_ZONE: &str = "freenames-zone";
pub const UNKNOWN: &str = "unknown";

impl Kind {
    /// The name stored in `contracts.kind`.
    pub fn name(&self) -> &'static str {
        match self {
            Kind::Website => WEBSITE,
            Kind::AppOwned { .. } => APP_OWNED,
            Kind::FreenamesRegistry => FREENAMES_REGISTRY,
            Kind::FreenamesZone => FREENAMES_ZONE,
            Kind::Unknown => UNKNOWN,
        }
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

/// `app` looks the code hash up in the app map; it is only asked when nothing else matched.
pub fn classify(
    code_hash: &str,
    state: &[u8],
    app: impl FnOnce() -> Result<Option<App>>,
) -> Result<Kind> {
    if code_hash == *REGISTRY_CODE_HASH {
        return Ok(Kind::FreenamesRegistry);
    }
    if code_hash == *ZONE_CODE_HASH {
        return Ok(Kind::FreenamesZone);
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
        assert_eq!(
            classify(&ZONE_CODE_HASH, b"{}", app).unwrap(),
            Kind::FreenamesZone
        );
        assert_eq!(classify("X", b"{}", none).unwrap(), Kind::Unknown);
        assert_eq!(classify("X", b"{}", app).unwrap().name(), APP_OWNED);
        let mut web = 0u64.to_be_bytes().to_vec();
        web.extend_from_slice(&0u64.to_be_bytes());
        assert_eq!(classify("X", &web, app).unwrap(), Kind::Website);
    }
}

//! The UI's settings (DESIGN §6 "Settings"), kept on the user's node by the settings
//! delegate (`clover-settings`, a generic key/value store like River's chat delegate).
//! The URL hash still wins: a link with `idx=` or `nsfw=1` applies to that visit.

use clover_settings::Entries;
use freenet_stdlib::prelude::{Delegate, DelegateCode, DelegateKey, Parameters};

/// The delegate's wasm, committed: its key is the hash of these bytes (see
/// `scripts/build-settings-delegate.sh`).
pub const DELEGATE_WASM: &[u8] = include_bytes!("../../clover-settings/delegate.wasm");
/// The key of [`DELEGATE_WASM`]; a test fails when the wasm changes by accident.
#[cfg(test)]
const DELEGATE_KEY: &str = "8skEPoGdSciomb7myor3koLKsUACQqXyxhYbNNCi5nsE";

/// The trust list's `idx=` value.
pub const IDX: &str = "idx";
/// Show NSFW results: `"1"` or `"0"`.
pub const NSFW: &str = "nsfw";
/// The reader beside the results, on wide windows: `"1"` or `"0"`.
pub const SIDE: &str = "side";

pub fn delegate() -> Delegate<'static> {
    Delegate::from((
        &DelegateCode::from(DELEGATE_WASM.to_vec()),
        &Parameters::from(Vec::<u8>::new()),
    ))
}

pub fn delegate_key() -> DelegateKey {
    delegate().key().clone()
}

/// Marks an export file.
const FORMAT: &str = "clover-search settings";

/// An export file: `{"clover-search settings": 1, "settings": {key: value}}`.
pub fn export_file(entries: &Entries) -> String {
    let mut doc = serde_json::Map::new();
    doc.insert(FORMAT.into(), 1.into());
    doc.insert(
        "settings".into(),
        serde_json::to_value(entries).expect("strings"),
    );
    serde_json::to_string_pretty(&doc).expect("JSON")
}

/// The settings in an export file.
pub fn import_file(text: &str) -> Result<Entries, String> {
    let doc: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("not a settings file: {e}"))?;
    if doc.get(FORMAT).and_then(|v| v.as_u64()) != Some(1) {
        return Err("not a clover-search settings file".into());
    }
    serde_json::from_value(doc.get("settings").cloned().unwrap_or_default())
        .map_err(|e| format!("bad settings in the file: {e}"))
}

/// `hash` with the stored `idx` and `nsfw` added where it has none (the URL wins),
/// or in place of its own when `replace` (an import).
pub fn apply_to_hash(hash: &str, stored: &Entries, replace: bool) -> String {
    let kept;
    let hash = if replace {
        let h = hash.strip_prefix('#').unwrap_or(hash);
        kept = format!(
            "#{}",
            h.split('&')
                .filter(|kv| !kv.starts_with("idx=") && !kv.starts_with("nsfw="))
                .collect::<Vec<_>>()
                .join("&")
        );
        kept.as_str()
    } else {
        hash
    };
    let mut out = hash.to_owned();
    let mut add = |kv: String| {
        if out.is_empty() || out == "#" {
            out = format!("#{kv}");
        } else {
            out = format!("{out}&{kv}");
        }
    };
    if crate::link::hash_param(hash, "idx").is_none()
        && let Some(idx) = stored.get(IDX).filter(|v| !v.is_empty())
    {
        add(format!("idx={idx}"));
    }
    if !crate::link::hash_nsfw(hash) && stored.get(NSFW).map(String::as_str) == Some("1") {
        add("nsfw=1".into());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn committed_wasm_has_the_recorded_key() {
        assert_eq!(
            delegate_key().encode(),
            DELEGATE_KEY,
            "delegate.wasm changed: that is a new delegate with empty storage"
        );
    }

    #[test]
    fn export_import_and_hash() {
        let e: Entries = [("idx", "Vk:Me"), ("nsfw", "1"), ("side", "1")]
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .into();
        assert_eq!(import_file(&export_file(&e)).unwrap(), e);
        assert!(import_file("{\"settings\": {}}").is_err());
        assert_eq!(apply_to_hash("", &e, false), "#idx=Vk:Me&nsfw=1");
        assert_eq!(apply_to_hash("#q=a", &e, false), "#q=a&idx=Vk:Me&nsfw=1");
        assert_eq!(apply_to_hash("#q=a&idx=X", &e, false), "#q=a&idx=X&nsfw=1");
        assert_eq!(
            apply_to_hash("#q=a&idx=X&nsfw=1", &Entries::new(), true),
            "#q=a"
        );
        assert_eq!(
            apply_to_hash("#q=a&nsfw=1", &Entries::new(), false),
            "#q=a&nsfw=1"
        );
    }
}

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
const DELEGATE_KEY: &str = "CYy35gSfH4sa3tKMzhMQ9U81vHDjypNXRqBVFAgY7hJt";

/// The trust list's `idx=` value.
pub const IDX: &str = "idx";
/// Show NSFW results: `"1"` or `"0"`.
pub const NSFW: &str = "nsfw";
/// The reader beside the results, on wide windows: `"1"` or `"0"`.
pub const SIDE: &str = "side";
/// Show the LLM's titles and descriptions in results: `"1"` or `"0"`.
pub const LLM: &str = "llm";
/// Send error reports through sentry-relay (DESIGN §6 "Error reports"): `"1"` or `"0"`.
pub const REPORTS: &str = "reports";
/// The anonymous content-reporting key's secret, hex (DESIGN §14); made on first use.
pub const REPORT_KEY: &str = "report-key";
/// The Viso persona signed in for content reports: `content_report::Viso` as JSON.
pub const VISO: &str = "viso";
/// A Viso sign-in under way: `content_report::Pending` as JSON.
pub const VISO_PENDING: &str = "viso-pending";

/// Earlier generations of the delegate, newest first: (code hash, key), base58. When
/// the current delegate holds nothing, the UI copies the newest one that holds
/// something (as River's `legacy_delegates.toml`). Add the outgoing generation here
/// before rebuilding `delegate.wasm`; never remove one.
pub const LEGACY_DELEGATES: &[(&str, &str)] = &[
    // 2026-12-02: settings only (no search history).
    (
        "7rEqb5LjPesDvD8fxt4ujv9gfMHFS15sPEvLTa3g416y",
        "8skEPoGdSciomb7myor3koLKsUACQqXyxhYbNNCi5nsE",
    ),
];

/// [`LEGACY_DELEGATES`]' keys, newest first.
pub fn legacy_keys() -> Vec<DelegateKey> {
    LEGACY_DELEGATES
        .iter()
        .map(|(code, _)| {
            DelegateKey::from_params(*code, &Parameters::from(Vec::<u8>::new()))
                .expect("a legacy code hash is base58")
        })
        .collect()
}

/// Set once the current delegate has been filled from a legacy one, or found that
/// none holds anything: it is not empty any more, so the search is not repeated.
pub const MIGRATED: &str = "migrated";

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

/// An export file: `{"clover-search settings": 1, "settings": {key: value},
/// "history": [query, …]}`.
/// Keys never written to an export file: secrets that sign reports as this user.
pub const NOT_EXPORTED: &[&str] = &[REPORT_KEY, VISO, VISO_PENDING];

pub fn export_file(entries: &Entries, history: &[String]) -> String {
    let mut doc = serde_json::Map::new();
    doc.insert(FORMAT.into(), 1.into());
    let mut entries = entries.clone();
    entries.retain(|k, _| !NOT_EXPORTED.contains(&k.as_str()));
    doc.insert(
        "settings".into(),
        serde_json::to_value(&entries).expect("strings"),
    );
    doc.insert(
        "history".into(),
        serde_json::to_value(history).expect("strings"),
    );
    serde_json::to_string_pretty(&doc).expect("JSON")
}

/// The settings and search history in an export file (files from before the history
/// have none).
pub fn import_file(text: &str) -> Result<(Entries, Vec<String>), String> {
    let doc: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("not a settings file: {e}"))?;
    if doc.get(FORMAT).and_then(|v| v.as_u64()) != Some(1) {
        return Err("not a clover-search settings file".into());
    }
    let entries = serde_json::from_value(doc.get("settings").cloned().unwrap_or_default())
        .map_err(|e| format!("bad settings in the file: {e}"))?;
    let history = match doc.get("history") {
        Some(h) => serde_json::from_value(h.clone())
            .map_err(|e| format!("bad search history in the file: {e}"))?,
        None => vec![],
    };
    Ok((entries, history))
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
    fn legacy_keys_match_their_records() {
        let keys = legacy_keys();
        for (k, (_, recorded)) in keys.iter().zip(LEGACY_DELEGATES) {
            assert_eq!(k.encode(), *recorded);
        }
        assert!(
            !keys.contains(&delegate_key()),
            "the current one is not legacy"
        );
    }

    #[test]
    fn export_import_and_hash() {
        let e: Entries = [("idx", "Vk:Me"), ("nsfw", "1"), ("side", "1")]
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .into();
        let h = vec!["cats".to_owned(), "dogs".to_owned()];
        assert_eq!(import_file(&export_file(&e, &h)).unwrap(), (e.clone(), h));
        let mut secret = e.clone();
        secret.insert(REPORT_KEY.into(), "00".into());
        secret.insert(VISO.into(), "{}".into());
        assert_eq!(import_file(&export_file(&secret, &[])).unwrap().0, e);
        let older = r#"{"clover-search settings": 1, "settings": {"side": "1"}}"#;
        assert!(import_file(older).unwrap().1.is_empty());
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

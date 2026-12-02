//! clover-search's settings delegate (DESIGN §6 "Settings"): a generic key/value store
//! in the node's delegate secret storage, like River's chat delegate. Keys are
//! partitioned by the calling web app, so only the clover-search UI reads its own.
//!
//! It also keeps the search history: up to [`MAX_HISTORY`] queries, newest first, local
//! to the node (DESIGN §6 "Search history").
//!
//! The UI embeds the built wasm (`delegate.wasm`, committed): a delegate's key is the
//! hash of its code, so a rebuild would be a new delegate with empty storage. Rebuild
//! only on purpose, with `scripts/build-settings-delegate.sh`.

// `#[delegate]` checks a `trace` feature this crate does not have (as River).
#![allow(unexpected_cfgs)]

use std::collections::{BTreeMap, BTreeSet};

use freenet_stdlib::prelude::*;
use serde::{Deserialize, Serialize};

/// Every setting of one web app, for export and import.
pub type Entries = BTreeMap<String, String>;

/// What the UI asks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Get {
        key: String,
    },
    /// `None` deletes the key.
    Set {
        key: String,
        value: Option<String>,
    },
    /// Every key and value, e.g. to move them to another node or delegate version.
    Export,
    /// Store all of `entries` (other keys stay), and add `history` after the current
    /// history.
    Import {
        entries: Entries,
        #[serde(default)]
        history: Vec<String>,
    },
    /// The search history, newest first.
    HistoryGet,
    /// Put `query` first (moved there if it is already in), keeping [`MAX_HISTORY`].
    HistoryAdd {
        query: String,
    },
    /// Remove `query` from the history.
    HistoryRemove {
        query: String,
    },
    HistoryClear,
}

/// Queries the history keeps.
pub const MAX_HISTORY: usize = 20;

/// What the delegate answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Response {
    Value {
        key: String,
        value: Option<String>,
    },
    Stored {
        key: String,
    },
    Exported {
        entries: Entries,
        /// Absent from a delegate that predates the history.
        #[serde(default)]
        history: Vec<String>,
    },
    /// The history after the request, newest first.
    History {
        items: Vec<String>,
    },
    Imported {
        count: usize,
    },
    Failed {
        key: String,
        error: String,
    },
}

/// The correlation key of [`Request::Export`] and [`Request::Import`] (setting keys
/// can't hold a NUL from the UI).
pub const EXPORT_KEY: &str = "\0export";
pub const IMPORT_KEY: &str = "\0import";
/// The correlation key of every history request.
pub const HISTORY_KEY: &str = "\0history";

impl Request {
    /// What the answer is matched by.
    pub fn key(&self) -> &str {
        match self {
            Self::Get { key } | Self::Set { key, .. } => key,
            Self::Export => EXPORT_KEY,
            Self::Import { .. } => IMPORT_KEY,
            Self::HistoryGet
            | Self::HistoryAdd { .. }
            | Self::HistoryRemove { .. }
            | Self::HistoryClear => HISTORY_KEY,
        }
    }
    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a request serializes")
    }
}

impl Response {
    pub fn key(&self) -> &str {
        match self {
            Self::Value { key, .. } | Self::Stored { key } | Self::Failed { key, .. } => key,
            Self::Exported { .. } => EXPORT_KEY,
            Self::Imported { .. } => IMPORT_KEY,
            Self::History { .. } => HISTORY_KEY,
        }
    }
    pub fn from_bytes(b: &[u8]) -> Result<Self, String> {
        serde_json::from_slice(b).map_err(|e| format!("undecodable settings answer: {e}"))
    }
}

/// The delegate's storage, a trait so the logic is testable natively.
pub trait Store {
    fn get(&self, key: &[u8]) -> Option<Vec<u8>>;
    fn set(&mut self, key: &[u8], value: &[u8]) -> bool;
    fn remove(&mut self, key: &[u8]);
}

impl Store for DelegateCtx {
    fn get(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.get_secret(key)
    }
    fn set(&mut self, key: &[u8], value: &[u8]) -> bool {
        self.set_secret(key, value)
    }
    fn remove(&mut self, key: &[u8]) {
        self.remove_secret(key);
    }
}

/// Answer `req` from web app `origin` (its contract id, base58). Values live under
/// `<origin>:<key>`, the list of keys under `<origin>\0keys` (the store can't list).
pub fn handle(store: &mut impl Store, origin: &str, req: Request) -> Response {
    let stored = |key: &str| format!("{origin}:{key}").into_bytes();
    let index_key = format!("{origin}\0keys").into_bytes();
    let mut index: BTreeSet<String> = store
        .get(&index_key)
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let failed = |key: &str| Response::Failed {
        key: key.to_owned(),
        error: "the node did not store the value".into(),
    };
    let save_index = |store: &mut dyn Store, index: &BTreeSet<String>| {
        store.set(
            &index_key,
            &serde_json::to_vec(index).expect("keys serialize"),
        )
    };
    let history_key = format!("{origin}\0history").into_bytes();
    let history: Vec<String> = store
        .get(&history_key)
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    // `items`, newest first, each once, at most MAX_HISTORY, stored; the answer.
    let save_history = |store: &mut dyn Store, items: Vec<String>| {
        let mut seen = BTreeSet::new();
        let items: Vec<String> = items
            .into_iter()
            .map(|q| q.trim().to_owned())
            .filter(|q| !q.is_empty() && seen.insert(q.clone()))
            .take(MAX_HISTORY)
            .collect();
        let ok = if items.is_empty() {
            store.remove(&history_key);
            true
        } else {
            store.set(&history_key, &serde_json::to_vec(&items).expect("strings"))
        };
        if ok {
            Response::History { items }
        } else {
            failed(HISTORY_KEY)
        }
    };
    match req {
        Request::Get { key } => {
            let value = store
                .get(&stored(&key))
                .map(|v| String::from_utf8_lossy(&v).into_owned());
            Response::Value { key, value }
        }
        Request::Set { key, value: None } => {
            store.remove(&stored(&key));
            if index.remove(&key) && !save_index(store, &index) {
                return failed(&key);
            }
            Response::Stored { key }
        }
        Request::Set {
            key,
            value: Some(v),
        } => {
            if !store.set(&stored(&key), v.as_bytes())
                || (index.insert(key.clone()) && !save_index(store, &index))
            {
                return failed(&key);
            }
            Response::Stored { key }
        }
        Request::Export => Response::Exported {
            history,
            entries: index
                .iter()
                .filter_map(|k| {
                    let v = store.get(&stored(k))?;
                    Some((k.clone(), String::from_utf8_lossy(&v).into_owned()))
                })
                .collect(),
        },
        Request::Import {
            entries,
            history: imported,
        } => {
            for (k, v) in &entries {
                if !store.set(&stored(k), v.as_bytes()) {
                    return failed(k);
                }
                index.insert(k.clone());
            }
            if !save_index(store, &index) {
                return failed(IMPORT_KEY);
            }
            if !imported.is_empty() {
                let merged = history.into_iter().chain(imported).collect();
                if let Response::Failed { .. } = save_history(store, merged) {
                    return failed(IMPORT_KEY);
                }
            }
            Response::Imported {
                count: entries.len(),
            }
        }
        Request::HistoryGet => Response::History { items: history },
        Request::HistoryAdd { query } => {
            save_history(store, std::iter::once(query).chain(history).collect())
        }
        Request::HistoryRemove { query } => save_history(
            store,
            history.into_iter().filter(|q| *q != query.trim()).collect(),
        ),
        Request::HistoryClear => save_history(store, vec![]),
    }
}

pub struct SettingsDelegate;

#[delegate]
impl DelegateInterface for SettingsDelegate {
    fn process(
        ctx: &mut DelegateCtx,
        _parameters: Parameters<'static>,
        origin: Option<MessageOrigin>,
        message: InboundDelegateMsg,
    ) -> Result<Vec<OutboundDelegateMsg>, DelegateError> {
        // Only web apps, each in its own key space; never other delegates.
        let Some(MessageOrigin::WebApp(app)) = origin else {
            return Err(DelegateError::Other(
                "the settings delegate answers web apps only".into(),
            ));
        };
        let InboundDelegateMsg::ApplicationMessage(msg) = message else {
            return Ok(vec![]);
        };
        let req: Request = serde_json::from_slice(&msg.payload)
            .map_err(|e| DelegateError::Deser(format!("settings request: {e}")))?;
        let resp = handle(ctx, &app.to_string(), req);
        let payload = serde_json::to_vec(&resp).map_err(|e| DelegateError::Other(e.to_string()))?;
        Ok(vec![OutboundDelegateMsg::ApplicationMessage(
            ApplicationMessage::new(payload)
                .with_context(msg.context)
                .processed(true),
        )])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[derive(Default)]
    struct Mem(HashMap<Vec<u8>, Vec<u8>>);
    impl Store for Mem {
        fn get(&self, key: &[u8]) -> Option<Vec<u8>> {
            self.0.get(key).cloned()
        }
        fn set(&mut self, key: &[u8], value: &[u8]) -> bool {
            self.0.insert(key.to_vec(), value.to_vec());
            true
        }
        fn remove(&mut self, key: &[u8]) {
            self.0.remove(key);
        }
    }

    fn get(s: &mut Mem, origin: &str, key: &str) -> Option<String> {
        match handle(s, origin, Request::Get { key: key.into() }) {
            Response::Value { value, .. } => value,
            r => panic!("{r:?}"),
        }
    }

    #[test]
    fn set_get_delete_per_origin() {
        let mut s = Mem::default();
        let set = |v: Option<&str>| Request::Set {
            key: "nsfw".into(),
            value: v.map(Into::into),
        };
        assert_eq!(
            handle(&mut s, "A", set(Some("1"))),
            Response::Stored { key: "nsfw".into() }
        );
        assert_eq!(get(&mut s, "A", "nsfw").as_deref(), Some("1"));
        assert_eq!(get(&mut s, "B", "nsfw"), None, "another app sees nothing");
        handle(&mut s, "A", set(None));
        assert_eq!(get(&mut s, "A", "nsfw"), None);
        let r = Request::Get { key: "k".into() };
        assert_eq!(serde_json::from_slice::<Request>(&r.to_bytes()).unwrap(), r);
    }

    #[test]
    fn export_then_import_elsewhere() {
        let mut old = Mem::default();
        for (k, v) in [("idx", "abc"), ("side", "1"), ("gone", "x")] {
            handle(
                &mut old,
                "A",
                Request::Set {
                    key: k.into(),
                    value: Some(v.into()),
                },
            );
        }
        handle(
            &mut old,
            "A",
            Request::Set {
                key: "gone".into(),
                value: None,
            },
        );
        handle(
            &mut old,
            "B",
            Request::Set {
                key: "other".into(),
                value: Some("app".into()),
            },
        );
        let Response::Exported { entries, .. } = handle(&mut old, "A", Request::Export) else {
            panic!()
        };
        let want: Entries = [("idx", "abc"), ("side", "1")]
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .into();
        assert_eq!(entries, want, "only this app's live keys");

        let mut new = Mem::default();
        assert_eq!(
            handle(
                &mut new,
                "A",
                Request::Import {
                    entries,
                    history: vec![]
                }
            ),
            Response::Imported { count: 2 }
        );
        assert_eq!(get(&mut new, "A", "side").as_deref(), Some("1"));
        assert_eq!(
            handle(&mut new, "A", Request::Export),
            Response::Exported {
                entries: want,
                history: vec![]
            }
        );
    }

    fn history(s: &mut Mem, origin: &str, req: Request) -> Vec<String> {
        match handle(s, origin, req) {
            Response::History { items } => items,
            r => panic!("{r:?}"),
        }
    }

    #[test]
    fn history_add_move_remove_clear_cap() {
        let mut s = Mem::default();
        let add = |q: &str| Request::HistoryAdd { query: q.into() };
        history(&mut s, "A", add("cats"));
        history(&mut s, "A", add("dogs"));
        assert_eq!(
            history(&mut s, "A", add(" cats ")),
            ["cats", "dogs"],
            "moved first"
        );
        assert_eq!(
            history(&mut s, "A", add("  ")),
            ["cats", "dogs"],
            "blank ignored"
        );
        assert!(
            history(&mut s, "B", Request::HistoryGet).is_empty(),
            "per app"
        );
        assert_eq!(
            history(
                &mut s,
                "A",
                Request::HistoryRemove {
                    query: "cats".into()
                }
            ),
            ["dogs"]
        );
        for i in 0..30 {
            history(&mut s, "A", add(&format!("q{i}")));
        }
        let h = history(&mut s, "A", Request::HistoryGet);
        assert_eq!(h.len(), MAX_HISTORY);
        assert_eq!((h[0].as_str(), h[19].as_str()), ("q29", "q10"));
        assert!(history(&mut s, "A", Request::HistoryClear).is_empty());
        assert!(history(&mut s, "A", Request::HistoryGet).is_empty());
    }

    #[test]
    fn history_travels_with_export_and_import() {
        let mut old = Mem::default();
        history(&mut old, "A", Request::HistoryAdd { query: "a".into() });
        history(&mut old, "A", Request::HistoryAdd { query: "b".into() });
        let Response::Exported {
            entries,
            history: h,
        } = handle(&mut old, "A", Request::Export)
        else {
            panic!()
        };
        assert_eq!(h, ["b", "a"]);
        let mut new = Mem::default();
        history(&mut new, "A", Request::HistoryAdd { query: "a".into() });
        history(&mut new, "A", Request::HistoryAdd { query: "c".into() });
        handle(
            &mut new,
            "A",
            Request::Import {
                entries,
                history: h,
            },
        );
        assert_eq!(
            history(&mut new, "A", Request::HistoryGet),
            ["c", "a", "b"],
            "current first, then the imported ones not already in"
        );
        // An older delegate's export has no history.
        let old_answer = r#"{"Exported":{"entries":{"side":"1"}}}"#;
        let Response::Exported { history, .. } =
            Response::from_bytes(old_answer.as_bytes()).unwrap()
        else {
            panic!()
        };
        assert!(history.is_empty());
    }
}

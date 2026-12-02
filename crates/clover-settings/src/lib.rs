//! clover-search's settings delegate (DESIGN §6 "Settings"): a generic key/value store
//! in the node's delegate secret storage, like River's chat delegate. Keys are
//! partitioned by the calling web app, so only the clover-search UI reads its own.
//!
//! The UI embeds the built wasm (`delegate.wasm`, committed): a delegate's key is the
//! hash of its code, so a rebuild would be a new delegate with empty storage. Rebuild
//! only on purpose, with `scripts/build-settings-delegate.sh`.

use freenet_stdlib::prelude::*;
use serde::{Deserialize, Serialize};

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
}

/// What the delegate answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Response {
    Value { key: String, value: Option<String> },
    Stored { key: String },
    Failed { key: String, error: String },
}

impl Request {
    pub fn key(&self) -> &str {
        match self {
            Self::Get { key } | Self::Set { key, .. } => key,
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

/// Answer `req` from web app `origin` (its contract id, base58).
pub fn handle(store: &mut impl Store, origin: &str, req: Request) -> Response {
    let stored = |key: &str| format!("{origin}:{key}").into_bytes();
    match req {
        Request::Get { key } => {
            let value = store
                .get(&stored(&key))
                .map(|v| String::from_utf8_lossy(&v).into_owned());
            Response::Value { key, value }
        }
        Request::Set { key, value: None } => {
            store.remove(&stored(&key));
            Response::Stored { key }
        }
        Request::Set {
            key,
            value: Some(v),
        } => {
            if store.set(&stored(&key), v.as_bytes()) {
                Response::Stored { key }
            } else {
                Response::Failed {
                    key,
                    error: "the node did not store the value".into(),
                }
            }
        }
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
}

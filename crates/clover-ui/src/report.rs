//! Opt-in error reports (DESIGN §6 "Error reports"). The node's sandbox keeps the
//! UI from reaching Sentry, so a panic or an uncaught error becomes a Sentry event,
//! sealed to the sentry-relay at `CLOVER_SENTRY_RELAY` and dropped into its inbox
//! contract through the node; the relay forwards it to the UI's Sentry project.
//! Nothing is captured until the user turns reports on in the settings.
//!
//! Events carry the message, the panic location and the JS stack, never the page
//! address (it holds the search).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use freenet_stdlib::prelude::ContractKey;
use sentry_relay::Address;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;

use crate::node::Node;

/// Reports per page load; a panic loop must not flood the inbox.
const MAX_REPORTS: u32 = 10;

thread_local! {
    static ON: Cell<bool> = const { Cell::new(false) };
    static SENT: Cell<u32> = const { Cell::new(0) };
    static STATE: RefCell<Option<(Address, Rc<Node>)>> = const { RefCell::new(None) };
    /// The inbox, once resolved from the relay's pointer.
    static INBOX: RefCell<Option<ContractKey>> = const { RefCell::new(None) };
}

/// Built with a relay address: the settings offer error reports.
pub fn available() -> bool {
    crate::config::SENTRY_RELAY.is_some()
}

pub fn set_enabled(on: bool) {
    ON.set(on);
}

/// Start capturing (sending only while enabled): a panic hook in front of the
/// current one, and listeners for uncaught errors and rejections.
pub fn install(node: Rc<Node>) {
    let Some(text) = crate::config::SENTRY_RELAY else {
        return;
    };
    let address = match Address::parse(text) {
        Ok(a) => a,
        Err(e) => {
            web_sys::console::error_1(&format!("error reports are off: CLOVER_SENTRY_RELAY: {e}").into());
            return;
        }
    };
    STATE.set(Some((address, node)));

    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "panic".into());
        let at = info.location().map(|l| (l.file().to_owned(), l.line()));
        capture("fatal", "panic", message, at);
        previous(info);
    }));

    let Some(window) = web_sys::window() else {
        return;
    };
    let on_error = Closure::<dyn Fn(web_sys::ErrorEvent)>::new(|e: web_sys::ErrorEvent| {
        let at = (!e.filename().is_empty()).then(|| (e.filename(), e.lineno()));
        capture("error", "Error", e.message(), at);
    });
    let on_rejection = Closure::<dyn Fn(web_sys::PromiseRejectionEvent)>::new(
        |e: web_sys::PromiseRejectionEvent| {
            let reason = e.reason();
            let message = reason
                .dyn_ref::<js_sys::Error>()
                .map(|err| String::from(err.message()))
                .or_else(|| reason.as_string())
                .unwrap_or_else(|| "unhandled rejection".into());
            capture("error", "UnhandledRejection", message, None);
        },
    );
    let _ = window.add_event_listener_with_callback("error", on_error.as_ref().unchecked_ref());
    let _ = window
        .add_event_listener_with_callback("unhandledrejection", on_rejection.as_ref().unchecked_ref());
    // They live as long as the page.
    on_error.forget();
    on_rejection.forget();
}

fn capture(level: &str, kind: &str, message: String, at: Option<(String, u32)>) {
    if !ON.get() || SENT.get() >= MAX_REPORTS {
        return;
    }
    SENT.set(SENT.get() + 1);
    // js-sys has no binding for the non-standard `stack`.
    let stack = js_sys::Reflect::get(&js_sys::Error::new(""), &"stack".into())
        .ok()
        .and_then(|s| s.as_string())
        .unwrap_or_default();
    let frames: Vec<serde_json::Value> = at
        .map(|(file, line)| serde_json::json!({ "filename": file, "lineno": line, "in_app": true }))
        .into_iter()
        .collect();
    let event = serde_json::json!({
        "level": level,
        "platform": "native",
        "timestamp": js_sys::Date::now() / 1000.0,
        "release": concat!("clover-ui@", env!("CARGO_PKG_VERSION")),
        "environment": if cfg!(debug_assertions) { "development" } else { "production" },
        "exception": { "values": [{
            "type": kind,
            "value": message,
            "stacktrace": if frames.is_empty() { serde_json::Value::Null } else { serde_json::json!({ "frames": frames }) },
        }]},
        "extra": { "js_stack": stack },
    });
    let envelope = sentry_relay::event_envelope(event);
    wasm_bindgen_futures::spawn_local(async move {
        if let Err(e) = send(envelope).await {
            web_sys::console::warn_1(&format!("error report not sent: {e}").into());
        }
    });
}

async fn send(envelope: Vec<u8>) -> Result<(), String> {
    let (address, node) = STATE
        .with_borrow(|s| s.clone())
        .ok_or("error reports are not set up")?;
    let delta = address.push(&envelope)?;
    let inbox = match INBOX.with_borrow(|i| i.clone()) {
        Some(k) => k,
        None => {
            let pointer = node
                .get_state(address.pointer_id())
                .await
                .map_err(|e| format!("relay pointer: {e}"))?;
            let key = address.inbox_key(&pointer)?;
            INBOX.set(Some(key.clone()));
            key
        }
    };
    node.update(inbox, delta).await
}

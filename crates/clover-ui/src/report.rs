//! Opt-in error reports (DESIGN §6 "Error reports"), through sentry-relay's `browser`
//! module: the node's sandbox keeps the UI from reaching Sentry, so panics and uncaught
//! errors are sealed to the relay at `CLOVER_SENTRY_RELAY` and pushed into its inbox
//! through our node connection. Nothing is captured until the user turns reports on.

use std::rc::Rc;

use freenet_stdlib::prelude::{ContractInstanceId, ContractKey};
use sentry_relay::browser::{self, Options};
use sentry_relay::event::App;

use crate::node::Node;

/// Our node connection, as sentry-relay delivers through it.
struct Relay(Rc<Node>);

impl browser::Node for Relay {
    async fn get_state(&self, id: ContractInstanceId) -> Result<Vec<u8>, String> {
        self.0.get_state(id).await
    }

    async fn update(&self, key: ContractKey, delta: Vec<u8>) -> Result<(), String> {
        self.0.update(key, delta).await
    }
}

/// Built with a relay address: the settings offer error reports.
pub fn available() -> bool {
    crate::config::SENTRY_RELAY.is_some()
}

pub fn set_enabled(on: bool) {
    browser::set_enabled(on);
}

/// Start capturing (sent only while enabled).
pub fn install(node: Rc<Node>) {
    let Some(text) = crate::config::SENTRY_RELAY else {
        return;
    };
    match sentry_relay::Address::parse(text) {
        Ok(address) => browser::install(
            address,
            Rc::new(Relay(node)),
            Options {
                app: App {
                    release: concat!("clover-ui@", env!("CARGO_PKG_VERSION")).into(),
                    environment: if cfg!(debug_assertions) { "development" } else { "production" }.into(),
                },
                max_reports: 10,
            },
        ),
        Err(e) => web_sys::console::error_1(
            &format!("error reports are off: CLOVER_SENTRY_RELAY: {e}").into(),
        ),
    }
}

//! clover-search's search UI, a Dioxus web app served by the user's own
//! Freenet node. It fetches the signed index manifest and the content-addressed
//! chunks it lists over the node's WebSocket API and ranks in the browser
//! (DESIGN §6, §12). See README.md for building.

// Natively only the tests use the pure modules.
#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

mod content_report;
// The query path lives in clover-engine (shared with the search SDK); these keep
// the `crate::engine::…` paths the app uses.
#[cfg_attr(not(target_arch = "wasm32"), allow(unused_imports))]
use clover_engine::{engine, link, multi, progress, trust};
mod graph;
mod pager;
mod preview;
mod settings;
mod suggest;

#[cfg(target_arch = "wasm32")]
mod app;
#[cfg(target_arch = "wasm32")]
mod graph_view;
#[cfg(target_arch = "wasm32")]
mod node;
#[cfg(target_arch = "wasm32")]
mod report;
#[cfg(target_arch = "wasm32")]
mod report_dialog;
#[cfg(target_arch = "wasm32")]
mod rich;
#[cfg(target_arch = "wasm32")]
mod worker;

/// `PUBLISHER_VK`, `SHARD_CODE_HASH` and `CHUNK_CODE_HASH`, from the build environment.
#[cfg(clover_config)]
#[allow(dead_code)] // native builds only use them in tests
mod config {
    include!(concat!(env!("OUT_DIR"), "/config.rs"));
}

#[cfg(target_arch = "wasm32")]
fn main() {
    // The same wasm decodes contracts for the reader in a worker (see `worker`).
    if worker::is_worker() {
        worker::serve();
        return;
    }
    dioxus::launch(app::App);
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    eprintln!(
        "clover-ui runs in the browser: build it with `dx build -p clover-ui` (see README.md)"
    );
    std::process::exit(2);
}

#[cfg(test)]
mod tests {
    #[cfg(clover_config)]
    #[test]
    fn configured_key_is_a_valid_ed25519_point() {
        ed25519_dalek::VerifyingKey::from_bytes(&super::config::PUBLISHER_VK).unwrap();
    }

    #[test]
    fn dev_env_matches_the_dev_seed() {
        let env = include_str!("../dev.env");
        let value = |k: &str| {
            env.lines()
                .find_map(|l| l.strip_prefix(k)?.strip_prefix('='))
                .unwrap_or_else(|| panic!("{k} missing from dev.env"))
        };
        let vk = ed25519_dalek::SigningKey::from_bytes(&[1; 32]).verifying_key();
        assert_eq!(
            value("CLOVER_PUBLISHER_VK"),
            bs58::encode(vk.as_bytes()).into_string()
        );
        for var in ["CLOVER_SHARD_CODE_HASH", "CLOVER_CHUNK_CODE_HASH"] {
            assert_eq!(
                bs58::decode(value(var)).into_vec().unwrap(),
                [0; 32],
                "{var}"
            );
        }
    }
}

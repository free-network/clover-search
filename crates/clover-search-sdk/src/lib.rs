//! Embeddable clover-search (DESIGN §6 "Search SDK"): the UI's query path
//! ([`clover_engine`]) as a wasm module for any Freenet site. `search.js`, served
//! next to it from the search UI's contract, loads it and offers `search()`,
//! `complete()` and a `<clover-search>` element. It talks to the visitor's own
//! node, like the UI, through the embedding page's WebSocket and auth token.

// Natively only the tests use the pure modules.
#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

mod rows;

#[cfg(target_arch = "wasm32")]
mod api;
#[cfg(target_arch = "wasm32")]
mod node;

/// `PUBLISHER_VK`, `SHARD_CODE_HASH` and `CHUNK_CODE_HASH`, from the build environment.
#[cfg(clover_config)]
#[allow(dead_code)] // the reports and error relay settings are the UI's
mod config {
    include!(concat!(env!("OUT_DIR"), "/config.rs"));
}

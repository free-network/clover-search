//! Compiles the publisher's verifying key and the shard contract's code hash
//! into the UI. Both are base58 (Bitcoin alphabet, as Freenet prints ids):
//!
//! * `CLOVER_PUBLISHER_VK`: the ed25519 public key that signs every shard.
//! * `CLOVER_SHARD_CODE_HASH`: BLAKE3 of `signed_shard_contract.wasm` (the manifest).
//! * `CLOVER_CHUNK_CODE_HASH`: BLAKE3 of `chunk_contract.wasm` (every other chunk).
//!
//! Optional: `CLOVER_SENTRY_RELAY`, the sentry-relay address (`<source>:<base58>`,
//! from `sentry-relay address`) error reports go to when the user turns them on.
//! Without it the UI offers no error reports.
//! Optional: `CLOVER_REPORTS_ADDRESS`, the content reports inbox (`reports:<base58>`,
//! from `clover-search reports-address`; DESIGN §14). Without it the UI offers no
//! reporting.
//!
//! There is no default: a UI built against the wrong key or code would
//! silently find nothing, so a wasm build without them fails. Native builds
//! (unit tests only; the app does not exist off the browser) accept them
//! missing, and then compile no app.

use std::env;
use std::fs;
use std::path::PathBuf;

const VARS: [&str; 3] = [
    "CLOVER_PUBLISHER_VK",
    "CLOVER_SHARD_CODE_HASH",
    "CLOVER_CHUNK_CODE_HASH",
];

fn main() {
    for var in VARS {
        println!("cargo::rerun-if-env-changed={var}");
    }
    println!("cargo::rerun-if-env-changed=CLOVER_SENTRY_RELAY");
    println!("cargo::rerun-if-env-changed=CLOVER_REPORTS_ADDRESS");
    let wasm = env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("wasm32");
    let values: Vec<Option<String>> = VARS.iter().map(|v| env::var(v).ok()).collect();

    let out = PathBuf::from(env::var("OUT_DIR").unwrap()).join("config.rs");
    let mut code = String::new();
    if values.iter().all(Option::is_some) {
        for (var, value) in VARS.iter().zip(&values) {
            let bytes = decode32(var, value.as_deref().unwrap());
            code += &format!(
                "pub const {}: [u8; 32] = {bytes:?};\n",
                &var["CLOVER_".len()..]
            );
        }
        let relay = env::var("CLOVER_SENTRY_RELAY").ok().filter(|r| !r.trim().is_empty());
        code += &format!("pub const SENTRY_RELAY: Option<&str> = {:?};\n", relay.as_deref().map(str::trim));
        let reports = env::var("CLOVER_REPORTS_ADDRESS").ok().filter(|r| !r.trim().is_empty());
        code += &format!("pub const REPORTS_ADDRESS: Option<&str> = {:?};\n", reports.as_deref().map(str::trim));
        println!("cargo::rustc-cfg=clover_config");
    } else if wasm {
        let missing: Vec<&str> = VARS
            .iter()
            .zip(&values)
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| *k)
            .collect();
        panic!(
            "\n\nclover-ui needs {} set at build time (base58, 32 bytes each).\n\
             For a local test build: `set -a; . crates/clover-ui/dev.env; set +a`\n\
             (see crates/clover-ui/README.md). Never deploy with the dev values.\n",
            missing.join(", ")
        );
    }
    println!("cargo::rustc-check-cfg=cfg(clover_config)");
    fs::write(out, code).unwrap();
}

fn decode32(var: &str, value: &str) -> [u8; 32] {
    let bytes = bs58::decode(value.trim())
        .into_vec()
        .unwrap_or_else(|e| panic!("{var} is not base58: {e}"));
    bytes
        .try_into()
        .unwrap_or_else(|b: Vec<u8>| panic!("{var} must decode to 32 bytes, got {}", b.len()))
}

#!/usr/bin/env bash
# Rebuild the settings delegate's wasm (crates/clover-settings/delegate.wasm).
# Its delegate key is the hash of this file: a new build is a new delegate with empty
# storage. Only rebuild on purpose; users move their settings with Export / Import.
set -euo pipefail
cd "$(dirname "$0")/.."
RUSTC_WRAPPER= cargo build --release --target wasm32-unknown-unknown \
  -p clover-settings --features freenet-main-delegate
cp target/wasm32-unknown-unknown/release/clover_settings.wasm crates/clover-settings/delegate.wasm
echo "Update SETTINGS_DELEGATE_KEY (crates/clover-ui/src/settings.rs): the test prints the new key."

#!/usr/bin/env bash
# Rebuild the settings delegate's wasm (crates/clover-settings/delegate.wasm).
# Its delegate key is the hash of this file: a new build is a new delegate with empty
# storage: record the outgoing one in LEGACY_DELEGATES first (the UI copies its data over).
set -euo pipefail
cd "$(dirname "$0")/.."
RUSTC_WRAPPER= cargo build --release --target wasm32-unknown-unknown \
  -p clover-settings --features freenet-main-delegate
cp target/wasm32-unknown-unknown/release/clover_settings.wasm crates/clover-settings/delegate.wasm
echo "First add the outgoing delegate to LEGACY_DELEGATES (crates/clover-ui/src/settings.rs) so its data is carried over; then update DELEGATE_KEY there: the test prints the new key."

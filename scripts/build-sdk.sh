#!/usr/bin/env bash
# Builds the search SDK (crates/clover-search-sdk, DESIGN §6 "Search SDK") into
# a built UI directory: <dist>/search.js, <dist>/sdk.html (its docs and demo)
# and <dist>/sdk/ (the wasm and its wasm-bindgen glue). Needs the UI's build configuration in the environment
# (CLOVER_PUBLISHER_VK, CLOVER_SHARD_CODE_HASH, CLOVER_CHUNK_CODE_HASH) and the
# dev shell's wasm-bindgen and wasm-opt.
set -euo pipefail
dist=${1:?usage: scripts/build-sdk.sh <built UI dir>}
cd "$(dirname "$0")/.."
target=${CARGO_TARGET_DIR:-target}
RUSTC_WRAPPER= cargo build --release --target wasm32-unknown-unknown -p clover-search-sdk
mkdir -p "$dist/sdk"
wasm-bindgen --target web --no-typescript --out-dir "$dist/sdk" \
  "$target/wasm32-unknown-unknown/release/clover_search_sdk.wasm"
# the features rustc emits for wasm32 (never --all-features: browsers lack some)
wasm-opt -Oz --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext \
  --enable-mutable-globals --enable-reference-types --enable-multivalue --strip-debug \
  "$dist/sdk/clover_search_sdk_bg.wasm" -o "$dist/sdk/clover_search_sdk_bg.wasm"
cp crates/clover-search-sdk/search.js "$dist/search.js"
cp crates/clover-search-sdk/sdk.html "$dist/sdk.html"
ls -la "$dist/search.js" "$dist/sdk.html" "$dist/sdk"

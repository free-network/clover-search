# clover-ui

The search UI of clover-search: a Dioxus web app served by the user's own
Freenet node. It GETs the signed index manifest and the content-addressed
chunks it lists over the node's WebSocket API, verifies them (the manifest
against the publisher key compiled into it, every chunk against its hash), and
ranks in the browser (DESIGN §6, §12).

Besides the compiled-in publisher, the user can add other publishers' keys in
the settings panel (gear icon); every index is searched and the results are
merged (DESIGN §6 "Several indexes"). The list is kept in the URL hash
(`#q=…&idx=<vk>[:<label>],…`), since the node's sandboxed iframe has no
storage: bookmark the page to keep it.

## Build configuration

Three values are compiled in. Both are **base58** (Bitcoin alphabet, the way
Freenet prints contract ids and code hashes), 32 bytes each, and have no
default: a wasm build without them fails.

| Variable | Value |
|---|---|
| `CLOVER_PUBLISHER_VK` | ed25519 public key that signs the shards |
| `CLOVER_SHARD_CODE_HASH` | BLAKE3 of `signed_shard_contract.wasm` (the manifest) |
| `CLOVER_CHUNK_CODE_HASH` | BLAKE3 of `chunk_contract.wasm` (every other chunk; freenet-shared `0a03cbe`: `Gbex8Wq2neZHeFv5nGdiDnvKSWvyQHimqphvEtrx2A6d`) |

The manifest's contract id is `blake3(shard_code_hash ‖ publisher_vk ‖
"manifest")`, a chunk's `blake3(chunk_code_hash ‖ content_hash ‖ kind)`, so a
wrong value makes every GET miss.

Optional: `CLOVER_SENTRY_RELAY`, the address from `sentry-relay address <key>
clover-search` (DESIGN §6 "Error reports"). With it the settings offer "Send error
reports"; without it the UI reports nothing.

`deploy-tool deploy` builds the wasm with DWARF and, before publishing, runs
sentry-relay's `sentry-wasm-debug-files` (deploy.toml `[build] post-build`): it adds a
build id, uploads the DWARF to Sentry's `clover-search-frontend` project and ships the
stripped wasm, so wasm frames in error reports are symbolicated. It needs the `sentry`
CLI logged in (`sentry auth login`).

For local work, `dev.env` holds dev values: the public key of the well-known
seed `[1; 32]` and all-zero code hashes (replace them with the hashes of the
wasm you publish a test index with). Never deploy a UI built with them.

```sh
set -a; . crates/clover-ui/dev.env; set +a
```

Native builds (`cargo test -p clover-ui`) need neither: only the pure modules
(shard verification, links, the query pipeline) compile there.

## Build and deploy

```sh
export CLOVER_PUBLISHER_VK=… CLOVER_SHARD_CODE_HASH=… CLOVER_CHUNK_CODE_HASH=…
cargo check -p clover-ui --target wasm32-unknown-unknown
dx build --package clover-ui --release            # what deploy-tool runs, plus --base-path
deploy-tool initial-web-deploy                    # once: keys + web container (publishes!)
deploy-tool deploy                                # publishes a new version
```

`deploy-tool` reads `deploy.toml` at the repo root and builds with `dx build
--package clover-ui --base-path /v1/contract/web/<container id>/ --release`.
The `dioxus` and `wasm-bindgen` versions in `Cargo.toml` are pinned to what
the installed `dx` 0.7.9 accepts; bump them together with `dx`.

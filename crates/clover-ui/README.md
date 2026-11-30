# clover-ui

The search UI of clover-search: a Dioxus web app served by the user's own
Freenet node. It GETs signed index shards over the node's WebSocket API,
verifies them against the publisher key compiled into it, and ranks in the
browser (DESIGN §6).

Besides the compiled-in publisher, the user can add other publishers' keys in
the settings panel (gear icon); every index is searched and the results are
merged (DESIGN §6 "Several indexes"). The list is kept in the URL hash
(`#q=…&idx=<vk>[:<label>],…`), since the node's sandboxed iframe has no
storage: bookmark the page to keep it.

## Build configuration

Two values are compiled in. Both are **base58** (Bitcoin alphabet, the way
Freenet prints contract ids and code hashes), 32 bytes each, and have no
default: a wasm build without them fails.

| Variable | Value |
|---|---|
| `CLOVER_PUBLISHER_VK` | ed25519 public key that signs the shards |
| `CLOVER_SHARD_CODE_HASH` | BLAKE3 of `signed_shard_contract.wasm` |

A shard's contract id is `blake3(code_hash ‖ publisher_vk ‖ shard_name)`, so a
wrong value makes every GET miss.

For local work, `dev.env` holds dev values: the public key of the well-known
seed `[1; 32]` and an all-zero code hash (replace it with the hash of the wasm
you publish test shards with). Never deploy a UI built with them.

```sh
set -a; . crates/clover-ui/dev.env; set +a
```

Native builds (`cargo test -p clover-ui`) need neither: only the pure modules
(shard verification, links, the query pipeline) compile there.

## Build and deploy

```sh
export CLOVER_PUBLISHER_VK=… CLOVER_SHARD_CODE_HASH=…
cargo check -p clover-ui --target wasm32-unknown-unknown
dx build --package clover-ui --release            # what deploy-tool runs, plus --base-path
deploy-tool initial-web-deploy                    # once: keys + web container (publishes!)
deploy-tool deploy                                # publishes a new version
```

`deploy-tool` reads `deploy.toml` at the repo root and builds with `dx build
--package clover-ui --base-path /v1/contract/web/<container id>/ --release`.
The `dioxus` and `wasm-bindgen` versions in `Cargo.toml` are pinned to what
the installed `dx` 0.7.9 accepts; bump them together with `dx`.

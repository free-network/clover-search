---
name: clover-publish
description: Publish a fresh clover-search index and UI to Freenet - stop the crawler, rebuild, reprocess, build, publish the v6 snapshot (chunks + signed manifest), keep it hosted with `seed`, redeploy the UI and verify the manifest round trip. Triggers on: publish clover-search, publish the index, reprocess and publish, release clover search, redeploy the clover UI, push a new index snapshot.
---

# clover-publish

The release round for clover-search, as run on index format v6. Run from the
repo root (`~/clover-search`). Order matters: the UI must never be ahead of
the published manifest (a UI rejects any other `format_version`).

## Fixed values

| What | Value |
|---|---|
| Data dir | `data/` (`crawl/` = original, `processed/` + `build/` = disposable) |
| Publisher key | `~/.config/clover-search/publisher.key` (0600, never in the repo) |
| Publisher vk (base58) | `8iYEogdevGziXsKDd3dPwDWDQAJQUH3nouYDDKxNmYNG` |
| Manifest contract (signed-shard) code hash | `8ZyomK9qgCFGavjjT45q9oCvb7NVstpQPdKWvFKvMvyv` |
| Chunk contract code hash | `Gbex8Wq2neZHeFv5nGdiDnvKSWvyQHimqphvEtrx2A6d` |
| UI site contract | `933fpshxJ83kA3CAPRqLqqPJge1bbdbZtqLwDAfZsEvN` |
| Node | `ws://127.0.0.1:7509` (the user's local node; must be running) |

If a code hash in freenet-shared changes (contract wasm rebuilt), every
address moves: update this table, `seeds`/docs, and republish everything.

## Steps

1. **Stop the crawler** (never reprocess/build while it writes):
   ```sh
   P=$(ps -eo pid,args | awk '/[t]arget\/release\/clover-search .* crawl/ {print $1}')
   [ -n "$P" ] && kill -INT $P   # wait until it exits
   ```
   Don't use `pkill -f <pattern>`: it also matches the shell running it.
2. **Rebuild the release binary** (sccache stalls on this machine; bypass it):
   ```sh
   RUSTC_WRAPPER= cargo build --release -p clover-search
   ```
3. **Reprocess** (offline, parallel, ~15 s for ~1.5k contracts):
   ```sh
   ./target/release/clover-search --data-dir data reprocess --force
   ```
   Check the final `Stats { … failed: 0 … }`.
4. **Build** the snapshot (~20 s; unchanged chunks keep their hashes):
   ```sh
   ./target/release/clover-search --data-dir data build
   ```
   Sanity-check before publishing:
   `./target/release/clover-search --data-dir data query --built data/build "freenet "`
   (also `type:asocial`, `river chat `).
5. **Publish** chunks never published, then the signed manifest last:
   ```sh
   ./target/release/clover-search --data-dir data publish \
     --key ~/.config/clover-search/publisher.key --timeout 240
   ```
   A PUT can time out on the live network. The command fails loudly; just
   **re-run it**: it resumes (accepted chunks are recorded in
   `data/build.sqlite`). Use `--dry-run` to preview.
6. **Keep it hosted**: chunks nobody reads or subscribes to can disappear.
   Run `seed` (long-running; subscribes to every live chunk, drops superseded
   snapshots after `--grace`, default 1d):
   ```sh
   ./target/release/clover-search --data-dir data seed
   ```
   Permanent setup: the flake's NixOS module (`services.clover-search`, seed
   service). Only enable it when the user asks.
7. **Redeploy the UI** (only after the manifest is published) from the Nix dev
   shell, which pins dx/wasm-bindgen to the `dioxus` pin and provides
   `deploy-tool`:
   ```sh
   CARGO_TARGET_DIR=<scratch dir> \
   CLOVER_PUBLISHER_VK=8iYEogdevGziXsKDd3dPwDWDQAJQUH3nouYDDKxNmYNG \
   CLOVER_SHARD_CODE_HASH=8ZyomK9qgCFGavjjT45q9oCvb7NVstpQPdKWvFKvMvyv \
   CLOVER_CHUNK_CODE_HASH=Gbex8Wq2neZHeFv5nGdiDnvKSWvyQHimqphvEtrx2A6d \
   nix develop -c deploy-tool deploy
   ```
   Site keys live in `~/.config/clover-search/` (deploy-tool's storage). A
   separate `CARGO_TARGET_DIR` keeps the dev-shell toolchain from
   invalidating the main `target/`.
8. **Verify the round trip**: fetch the manifest back from the network into a
   throwaway data dir and compare with the build:
   ```sh
   S=$(mktemp -d)
   printf '[[contract]]\nid = "<manifest id from publish output>"\nwhat = "manifest"\nfound_in = "verify"\n' > $S/seeds.toml
   ./target/release/clover-search --data-dir $S/data crawl --once --max 1 --seeds $S/seeds.toml
   ./target/release/clover-search --data-dir $S/data blobs get <manifest id> > $S/m
   cmp <(tail -c +73 $S/m) data/build/manifest && echo OK   # 72-byte signed header
   ```
   (The "Delta pointer not found" warning during that crawl is expected.)
   Then check the UI title:
   `curl -s -H "Sec-Fetch-Dest: iframe" "http://127.0.0.1:7509/v1/contract/web/933fpshxJ83kA3CAPRqLqqPJge1bbdbZtqLwDAfZsEvN/?__sandbox=1" | grep -o "<title>[^<]*"`
   and try it in a browser: `google-chrome --headless=new --remote-debugging-port=…`
   is installed here, driven over CDP from a small `node` script (the app runs in
   the shell's iframe target; evaluate there).

## Gotchas

- Don't run the crawler, `reprocess` and `build` at the same time on `data/`.
- `reprocess` without `--force` only redoes contracts with an outdated
  processor version; use `--force` for a full rebuild.
- Publishing is outward-facing: the user approved this flow; still don't
  publish a build whose sanity queries look wrong.
- Logs (`data-crawl*.log`, `reprocess*.log`, `build*.json`, `publish*.log`)
  are gitignored; delete them after the round.

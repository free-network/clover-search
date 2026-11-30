# clover-search

A full-text search engine for Freenet. A crawler reads contracts (websites,
Freebird, River, FreeNames, Atlas, …) through a local Freenet node, a builder
turns the crawl into a sharded index, and a publisher signs the shards and
PUTs them into Freenet, where the search UI (`clover-ui`) queries them.
See [DESIGN.md](DESIGN.md). How to search (words, prefixes, `type:` filters,
several indexes, what is indexed): [docs/search.md](docs/search.md).

## Quick start

```sh
nix develop                 # Rust, dx, wasm-bindgen-cli, deploy-tool
cargo run -p clover-search -- crawl --once      # crawl via ws://127.0.0.1:7509
cargo run -p clover-search -- query freenet     # search the local index
cargo run -p clover-search -- keygen ~/.config/clover-search/publisher.key
cargo run -p clover-search -- build
cargo run -p clover-search -- publish --key ~/.config/clover-search/publisher.key
```

Data goes to `data/` (`--data-dir`): `crawl/` (original), `processed/`
(rebuilt by `reprocess`), `build/` and `build.sqlite`. `sources search` needs
`GITHUB_TOKEN`, from the environment or a `.env` file.

## Running it

The flake has a NixOS module that runs the crawler as a service and builds and
publishes on a timer:

```nix
# flake.nix of the machine
inputs.clover-search.url = "git+file:///path/to/clover-search";

# configuration
imports = [ inputs.clover-search.nixosModules.default ];
services.clover-search = {
  enable = true;
  signingKeyFile = "/etc/clover-search/publisher.key";  # root-only is fine
  environmentFile = "/etc/clover-search/env";           # GITHUB_TOKEN=...; enables sources search
  # user = "alice"; dataDir = "/home/alice/clover-search/data";  # reuse an existing crawl
};
```

| Unit | Does |
|---|---|
| `clover-search-crawl.service` | `crawl`, continuously; restarts on failure |
| `clover-search-publish.timer` | daily: `build`, then `publish --republish-older-than 3d` |
| `clover-search-sources.timer` | weekly: `sources search --limit 10` (pauses the crawler meanwhile) |

Other options: `package`, `seedsFile` (default: this repo's `seeds.toml`),
`nodeUrl`, `publishSchedule`, `republishOlderThan`, `sourcesSearch.schedule`,
`sourcesSearch.limit`. Logs: `journalctl -u clover-search-crawl`.
The Freenet node must listen on 127.0.0.1:7509 (or set `nodeUrl`).

`nix flake check` builds the unit files of a test system with the module.

# clover-search

Full-text search engine for Freenet. Design: [DESIGN.md](DESIGN.md); search
syntax: [docs/search.md](docs/search.md).

- Build with `RUSTC_WRAPPER=` (sccache stalls here) or inside `nix develop`.
- Original crawl data (`data/crawl/`) is never derived; everything else under
  `data/` can be rebuilt offline with `clover-search reprocess`.
- Ask before new executive decisions; log accepted ones in DESIGN.md §11.

## Skills

- [clover-publish](.agents/skills/clover-publish/SKILL.md): reprocess, build,
  publish the index, keep it hosted, redeploy the UI, verify.
- [clover-update](.agents/skills/clover-update/SKILL.md): update and operate
  production on incus `atlas:freenet-prod-mkg` (build here, copy closure, switch, verify).

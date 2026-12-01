---
name: clover-update
description: Update and operate the production clover-search deployment on incus atlas:freenet-prod-mkg (NixOS container running a release-seeded Freenet node plus the clover-search crawl/publish/seed services). Build the system closure locally, copy only missing store paths into the container, switch, and verify. Triggers on: update prod, deploy clover-search to atlas, update freenet-prod-mkg, roll out a new clover-search version, check the prod crawler, prod publish status, restart the prod node.
---

# clover-update

Production runs in the incus container **`atlas:freenet-prod-mkg`** (remote
`atlas` = `https://atlas.si.plan.ai:8443`). Its NixOS flake is
`nixosConfigurations.freenet-prod-mkg` in the public repo
[free-network/nixos-infra](https://github.com/free-network/nixos-infra)
(`hosts/freenet-prod-mkg/`), checked out locally at `~/free-network-nixos-infra`
and cloned to `/etc/nixos` in the container. (Not `~/nixos-infra`: that is a
clone of NixOS/infra.) The test container `atlas:freenet-test-mkg` (Ubuntu) runs only a
Freenet node (`freenet service install --system`), no clover-search.

## What runs there

| Unit | What |
|---|---|
| `freenet-node.service` | Freenet node. Binary seeded on first start from the latest GitHub release (`freenet-x86_64-unknown-linux-musl.tar.gz`, SHA-256 checked against `SHA256SUMS.txt`) into `/var/lib/freenet/bin/freenet`; afterwards it updates itself (`ExecStopPost` → `freenet update`). Mirrors the unit `freenet service install --system` generates (see `freenet-node.nix`). |
| `clover-search-crawl.service` | Continuous crawl (no `--once`), data in `/var/lib/clover-search` |
| `clover-search-build.timer` | Daily `build`; on success starts `clover-search-publish` (retries every 5 min, up to 8×, without rebuilding) |
| `clover-search-seed.service` | Keeps published chunks subscribed/hosted |
| `clover-search-sources.timer` | Weekly GitHub code search (`GITHUB_TOKEN` env file) |

Secrets (root-only, never in the Nix store): `/var/lib/clover-search-secrets/publisher.key`
(the index signing key, same as `~/.config/clover-search/publisher.key`) and
`/var/lib/clover-search-secrets/env` (`GITHUB_TOKEN=…`).

The container has `security.nesting=true` and `networking.nftables.enable = true`.
OS-level changes (firewall backend etc.): use `switch-to-configuration boot`
and `incus restart atlas:freenet-prod-mkg` instead of `switch`.

## Update procedure

Build happens **locally** (user decision): the container has 4 GB RAM.

1. Push the clover-search change to `trunk` first (the flake pulls
   `github:free-network/clover-search`).
2. Update the lock and build the system closure:
   ```sh
   cd ~/free-network-nixos-infra && git pull
   nix flake update clover-search          # or `nix flake update` for nixpkgs too
   nix build .#nixosConfigurations.freenet-prod-mkg.config.system.build.toplevel -o /tmp/prod-system
   ```
   Prefer keeping `nixpkgs` on the revision the container already has (fewer
   paths to copy) unless the user wants an OS update.
3. Copy only the store paths the container lacks (`nix copy` has no incus
   transport; this streams a NAR export through `incus exec`):
   ```sh
   P=$(readlink -f /tmp/prod-system)
   nix-store -qR $P > /tmp/closure.txt          # dependencies first
   incus exec atlas:freenet-prod-mkg -- sh -c 'while read p; do [ -e "$p" ] || echo "$p"; done' < /tmp/closure.txt > /tmp/missing.txt
   nix-store --export $(cat /tmp/missing.txt) | incus exec atlas:freenet-prod-mkg -- nix-store --import
   incus exec atlas:freenet-prod-mkg -- nix-store --verify-path $P
   ```
4. Switch:
   ```sh
   incus exec atlas:freenet-prod-mkg -- sh -c "nix-env -p /nix/var/nix/profiles/system --set $P && $P/bin/switch-to-configuration switch"
   ```
5. Commit and push nixos-infra (`git commit -am "<what changed>" && git push`),
   then update the container's checkout:
   `incus exec atlas:freenet-prod-mkg -- git -C /etc/nixos pull --ff-only`
   (the previous standalone `/etc/nixos` repo is kept at `/etc/nixos.pre-infra`).
6. Verify (below).

A new clover-search **index format** also needs the UI redeployed and a
publish with the new format — follow the `clover-publish` skill for the UI
part; the server publishes the index on its daily timer, or trigger it:
`incus exec atlas:freenet-prod-mkg -- systemctl start clover-search-build` (builds, then publishes; `start clover-search-publish` alone re-publishes the last build).

## Verify / operate

```sh
incus exec atlas:freenet-prod-mkg -- systemctl is-active freenet-node clover-search-crawl clover-search-seed
incus exec atlas:freenet-prod-mkg -- systemctl list-timers --no-pager | grep clover
incus exec atlas:freenet-prod-mkg -- journalctl -u freenet-node -n 20 --no-pager
incus exec atlas:freenet-prod-mkg -- journalctl -u clover-search-crawl -n 20 --no-pager
incus exec atlas:freenet-prod-mkg -- journalctl -u clover-search-publish -n 30 --no-pager
incus exec atlas:freenet-prod-mkg -- /var/lib/freenet/bin/freenet --version
```

Frontier status (read-only):
`incus exec atlas:freenet-prod-mkg -- nix-shell -p sqlite --run "sqlite3 -readonly /var/lib/clover-search/crawl/crawl.sqlite 'SELECT status, count(*) FROM contracts GROUP BY status'"`

## Gotchas

- Data in `/var/lib/clover-search` must be owned by `clover-search` (after
  copying data in: `chown -R clover-search:clover-search /var/lib/clover-search`).
- Never name the node unit `freenet` on NixOS: `freenet update` rewrites a unit
  of that name and the store symlink is read-only.
- At boot the seeder may start before the node's API listens and fail once
  ("Connection refused"); systemd restarts it after 1 min. A fresh node
  refuses SUBSCRIBE for contracts it never held; the seeder GETs them first.
- A publish PUT can time out on the live network; the timer's next run (or a
  manual start) resumes where it stopped.
- The publisher key exists both locally and on prod. Don't publish from both
  at once (versions are timestamps; the newer manifest wins, but two builds
  from different data would flap).
- Disk on this workstation is tight (~45 GB free): `nix-collect-garbage` the
  old `/tmp/prod-system` closures after a rollout if space runs low.

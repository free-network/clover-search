#!/usr/bin/env bash
# deploy-tool's post-build step (deploy.toml), run on the built UI (its directory
# is the last argument): the search SDK into it, then the UI wasm's debug info
# to Sentry (needs the `sentry` CLI logged in).
set -euo pipefail
dist=${!#}
"$(dirname "$0")/build-sdk.sh" "$dist"
SENTRY_ORG=free-network SENTRY_PROJECT=clover-search-frontend sentry-wasm-debug-files "$dist"

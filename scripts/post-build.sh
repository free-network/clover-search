#!/usr/bin/env bash
# deploy-tool's post-build step (deploy.toml), run on the built UI (its directory
# is the last argument): the UI wasm's debug info to Sentry and stripped (needs
# the `sentry` CLI logged in), then the search SDK added. In that order: the
# Sentry step takes every .wasm it finds, and the SDK's carries no debug info.
set -euo pipefail
dist=${!#}
SENTRY_ORG=free-network SENTRY_PROJECT=clover-search-frontend sentry-wasm-debug-files "$dist"
"$(dirname "$0")/build-sdk.sh" "$dist"

#!/usr/bin/env bash
# The search SDK's Playwright test (crates/clover-search-sdk/tests/e2e) in the
# clover-search UI on your own node, against the live index.
#   scripts/sdk-e2e.sh <SDK dist dir>   a fresh build (scripts/build-sdk.sh), before deploying
#   scripts/sdk-e2e.sh                  the deployed /search.js
# Needs node/npm and google-chrome (or chromium).
set -euo pipefail
cd "$(dirname "$0")/.."
UI_ID=933fpshxJ83kA3CAPRqLqqPJge1bbdbZtqLwDAfZsEvN
export UI_URL="http://127.0.0.1:${WS_API_PORT:-7509}/v1/contract/web/$UI_ID/"
export CHROME=$(command -v google-chrome || command -v chromium)
if [ $# -gt 0 ]; then export SDK_DIST=$(realpath "$1"); fi
cd crates/clover-search-sdk/tests/e2e
[ -d node_modules ] || PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 npm ci --no-audit --no-fund
npx playwright test

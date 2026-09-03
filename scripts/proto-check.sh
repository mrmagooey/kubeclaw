#!/usr/bin/env bash
# Fails if src/gen is not what buf generate produces from proto/.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
npx buf lint
npx buf generate
if ! git diff --quiet --exit-code -- src/gen; then
  echo "src/gen is stale. Run: npm run proto:gen and commit the result."
  git --no-pager diff --stat -- src/gen
  exit 1
fi
echo "proto ok"

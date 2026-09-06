#!/usr/bin/env bash
# Copies the http-owned e2e files (kubeclaw-core repo-split Task F3) into a
# sibling kubeclaw-channel-http checkout, then removes them from core. Run
# once; re-running is safe (cp + git rm --ignore-unmatch are both idempotent)
# but there is no reason to run it twice on the same core state.
#
# Note on the file count: sub-plan F's own prose says "82" (5+2+7+7+61); the
# literal array below — copied verbatim from the plan and cross-checked
# against this checkout's e2e/ directory — has 81 entries (group 5 is 60, not
# 61). The 81-file array is what actually exists on disk; treat the "82" in
# the plan's prose as an off-by-one in its own arithmetic, not a missing file.
#
# Usage: scripts/split/move-e2e-to-http.sh <path-to-kubeclaw-channel-http>
set -euo pipefail
dest="${1:?usage: move-e2e-to-http.sh <kubeclaw-channel-http checkout>}"
here="$(cd "$(dirname "$0")/../.." && pwd)"
mkdir -p "$dest/e2e/lib" "$dest/e2e/manifests" "$dest/e2e/test-containers"

files=(
  attachment-delete.test.ts attachment-download.test.ts attachment-head.test.ts attachment-list.test.ts attachment-quota.test.ts
  audit.test.ts audit-slash.test.ts
  batch-slash-command.test.ts capabilities-slash-command.test.ts clear-slash-command.test.ts help-slash-command.test.ts search-slash-command.test.ts secret-slash-command.test.ts skills-slash-command.test.ts
  history-delete-by-id.test.ts history-delete.test.ts history-edited-at.test.ts history-edit.test.ts history-get-by-id.test.ts history-pagination.test.ts history-purge.test.ts
  capabilities-http.test.ts capabilities-tools.test.ts compact-summary.test.ts concurrent-sse.test.ts sse-catch-up.test.ts sse-keepalive.test.ts
  content-type-validation.test.ts cors-preflight.test.ts diag.test.ts empty-message.test.ts export.test.ts gif-webp-attachment.test.ts
  http-channel.test.ts image-attachment.test.ts inbound-message-persistence.test.ts jobs-http.test.ts jobs-id.test.ts
  memory-command.test.ts memory-http.test.ts message-id-ack.test.ts method-not-allowed.test.ts rate-limit.test.ts rate-limit-status.test.ts
  schedule-command.test.ts schedule-http.test.ts schedule-runs.test.ts schedule-write.test.ts search-http.test.ts secrets-http.test.ts secrets-write.test.ts
  sender-allowlist-drop.test.ts skills-http.test.ts specialist-catalog.test.ts specialist-mention-routing.test.ts specialists-list.test.ts
  unicode-roundtrip.test.ts version.test.ts whoami.test.ts minikube-live-data-facade.test.ts minikube-live-http-misc.test.ts
  job-logs.test.ts jobs-command.test.ts jobs-kill.test.ts schedule-history.test.ts schedule-next.test.ts schedule-pause.test.ts specialists-history.test.ts
  direct-llm-runner.test.ts group-profile.test.ts preprocessor-chain.test.ts recommendation-pattern.test.ts set-reminder.test.ts search-command.test.ts
  skill-harvest.test.ts skills-history.test.ts mock-onboarding.test.ts mock-usage.test.ts user-interaction.test.ts group-queue-concurrency.test.ts live-llm.test.ts
)
echo "moving ${#files[@]} test files"
for f in "${files[@]}"; do
  cp "$here/e2e/$f" "$dest/e2e/$f"
done

# lib_move: http owns these outright; core deletes its copy (Step 2 below).
# http-test-channel.ts is the one exception: the destination already has its
# own, more current version (references the real adapter, not the temporary
# fixtures/channel-image/ stand-in) — do not overwrite it.
lib_move=(mock-channel.ts test-db.ts live-llm.ts)
for f in "${lib_move[@]}"; do cp "$here/e2e/lib/$f" "$dest/e2e/lib/$f"; done

# lib_copy: both repos keep a copy. kube-context.ts/per-test-cluster.ts/
# port-forward.ts are already byte-identical in the destination (previously
# vendored there); only mock-llm-server.ts and skip-reporter.ts are new.
lib_copy=(mock-llm-server.ts skip-reporter.ts)
for f in "${lib_copy[@]}"; do cp "$here/e2e/lib/$f" "$dest/e2e/lib/$f"; done

cp "$here/e2e/manifests/mock-llm.yaml" "$dest/e2e/manifests/mock-llm.yaml"
cp -r "$here/e2e/test-containers/http-echo" "$dest/e2e/test-containers/http-echo"
cp -r "$here/e2e/test-containers/file-echo" "$dest/e2e/test-containers/file-echo"
cp "$here/vitest.live-llm.config.ts" "$dest/vitest.live-llm.config.ts"

# Untrimmed starting point for the ~28 moved files that still import
# ./setup.js or ./minikube-live-setup.js (core's shared-dev-cluster harness).
# Task 3 hands these over as-is (replacing this repo's own minimal e2e/setup.ts
# stand-in, of which core's is a strict superset — see move commit message);
# trimming them for this repo's own per-test cluster model is that repo's own
# future harness work, not this task's.
cp "$here/e2e/setup.ts" "$dest/e2e/setup.ts"
cp "$here/e2e/global-setup.ts" "$dest/e2e/global-setup.ts"
cp "$here/e2e/minikube-live-setup.ts" "$dest/e2e/minikube-live-setup.ts"

echo "copied. Now: cd $dest, add a vitest.e2e.config.ts (Task 3 Step 3), and commit."
echo "core-side cleanup (git rm) happens separately — see this plan's Step 2."

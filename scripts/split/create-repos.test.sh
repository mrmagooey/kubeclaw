#!/usr/bin/env bash
set -euo pipefail
root="$(git rev-parse --show-toplevel)"
out="$(mktemp -d)"
"$root/scripts/split/create-repos.sh" "$out" >/dev/null
for repo in $(grep -v '^#' "$root/scripts/split/manifest.tsv" | cut -f1 | sort -u); do
  [[ -d "$out/$repo/.git" ]] || { echo "no repo: $repo"; exit 1; }
  n=$(git -C "$out/$repo" rev-list --count HEAD)
  [[ "$n" == 1 ]] || { echo "$repo has $n commits, expected 1"; exit 1; }
done
[[ -f "$out/kubeclaw-channel-template/src/channel-runner.ts" ]] || { echo "template missing host"; exit 1; }
if find "$out" -path '*/src/k8s/ipc-redis.ts' | grep -q .; then echo "orchestrator IPC leaked into a split repo"; exit 1; fi
rm -rf "$out"
echo "create-repos ok"

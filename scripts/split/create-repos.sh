#!/usr/bin/env bash
# Creates each target repo as a fresh git repo populated from manifest.tsv at split-baseline.
# Usage: scripts/split/create-repos.sh [out-dir]
set -euo pipefail
root="$(git rev-parse --show-toplevel)"
out="${1:-$root/../kubeclaw-split}"
manifest="$root/scripts/split/manifest.tsv"
mkdir -p "$out"
tmp="$(mktemp -d)"
git -C "$root" archive split-baseline | tar -x -C "$tmp"

repos=$(grep -v '^#' "$manifest" | cut -f1 | sort -u)
for repo in $repos; do
  dir="$out/$repo"
  rm -rf "$dir"; mkdir -p "$dir"
  grep -v '^#' "$manifest" | awk -F'\t' -v r="$repo" '$1==r {print $2"\t"$3}' |
  while IFS=$'\t' read -r src dest; do
    mkdir -p "$dir/$(dirname "$dest")"
    if [[ "$src" == */ ]]; then
      mkdir -p "$dir/$dest"; cp -R "$tmp/$src." "$dir/$dest"
    else
      cp "$tmp/$src" "$dir/$dest"
    fi
  done
  echo 22 > "$dir/.nvmrc"
  cat > "$dir/README.md" <<EOF
# $repo

Imported from the KubeClaw monorepo at tag \`split-baseline\` (commit 1c86ad4).
Design: kubeclaw-core/docs/superpowers/specs/2026-09-02-repo-split-design.md

This repo is not yet buildable on its own. See the sub-plan that owns it in
kubeclaw-core/docs/superpowers/plans/2026-09-02-repo-split-00-master.md.
EOF
  mkdir -p "$dir/.github/workflows"
  cat > "$dir/.github/workflows/ci.yml" <<'EOF'
name: ci
on: [push, pull_request]
jobs:
  placeholder:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: echo "CI is wired up by this repo's sub-plan"
EOF
  git -C "$dir" init -q -b main
  git -C "$dir" add -A
  git -C "$dir" -c user.name=kubeclaw-split -c user.email=split@kubeclaw.invalid commit -q -m "chore: import from kubeclaw split-baseline (1c86ad4)"
  echo "created $dir ($(git -C "$dir" ls-files | wc -l) files)"
done
rm -rf "$tmp"

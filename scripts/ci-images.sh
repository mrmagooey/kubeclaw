#!/usr/bin/env bash
# scripts/ci-images.sh smoke LOCAL_TAG
# scripts/ci-images.sh tags
# scripts/ci-images.sh publish LOCAL_TAG
#
# The steps of .github/workflows/images.yml that are not an action, kept here so they can be run and tested off a runner.
#   smoke    the checks scripts/release.sh makes of the core images: broker and coordinator reject an unknown subcommand (non-zero,
#            and they say so); the operator image runs kubeclaw-store --help.
#   tags     prints the registry tags a push publishes, one per line, from GITHUB_REF and GITHUB_SHA: refs/heads/main gives `main`
#            and `sha-<first 12 hex>`; refs/tags/vX.Y.Z gives `X.Y.Z` and fails unless it equals charts/kubeclaw/Chart.yaml appVersion;
#            any other ref fails.
#   publish  tags kubeclaw-<name>:LOCAL_TAG as $IMAGE_PREFIX/kubeclaw-<name>:<tag> for each tag above and pushes it. A version tag
#            that already exists in the registry is skipped (scripts/release.sh --publish may have pushed it), never overwritten.
#
# Environment: IMAGE_PREFIX (publish; for example ghcr.io/mrmagooey), GITHUB_REF and GITHUB_SHA (tags, publish), DOCKER (default docker).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DOCKER="${DOCKER:-docker}"
NAMES=(broker coordinator operator)

die() { echo "ci-images.sh: $*" >&2; exit 1; }

app_version() {
  awk -F: '$1=="appVersion" {gsub(/["'"'"' \r]/,"",$2); print $2; exit}' "$ROOT/charts/kubeclaw/Chart.yaml"
}

smoke() {
  local tag="$1" n err
  for n in broker coordinator; do
    err="$("$DOCKER" run --rm "kubeclaw-$n:$tag" bogus-subcommand 2>&1 >/dev/null)" \
      && die "kubeclaw-$n:$tag: an unknown subcommand exited 0"
    grep -q 'unknown subcommand' <<<"$err" \
      || die "kubeclaw-$n:$tag: an unknown subcommand did not report 'unknown subcommand' (got: $err)"
    echo "ok kubeclaw-$n:$tag"
  done
  "$DOCKER" run --rm --entrypoint kubeclaw-store "kubeclaw-operator:$tag" --help >/dev/null \
    || die "kubeclaw-operator:$tag: kubeclaw-store --help failed"
  echo "ok kubeclaw-operator:$tag"
}

tags() {
  local ref="${GITHUB_REF:?GITHUB_REF is not set}" sha="${GITHUB_SHA:-}" v app
  case "$ref" in
    refs/heads/main)
      [[ "$sha" =~ ^[0-9a-f]{40}$ ]] || die "GITHUB_SHA is not a full commit id: '$sha'"
      printf 'main\nsha-%s\n' "${sha:0:12}"
      ;;
    refs/tags/v*)
      v="${ref#refs/tags/v}"
      [[ "$v" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "tag ${ref#refs/tags/} is not vX.Y.Z"
      app="$(app_version)"
      [ "$v" = "$app" ] || die "tag v$v does not match charts/kubeclaw/Chart.yaml appVersion '$app'"
      echo "$v"
      ;;
    *) die "no image tags for $ref (only refs/heads/main and refs/tags/vX.Y.Z publish)" ;;
  esac
}

publish() {
  local local_tag="$1" prefix="${IMAGE_PREFIX:?IMAGE_PREFIX is not set}" list t n dest
  list="$(tags)"
  for t in $list; do
    for n in "${NAMES[@]}"; do
      dest="$prefix/kubeclaw-$n:$t"
      if [[ "$t" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] && "$DOCKER" manifest inspect "$dest" >/dev/null 2>&1; then
        echo "skip $dest (already published)"
        continue
      fi
      "$DOCKER" tag "kubeclaw-$n:$local_tag" "$dest"
      "$DOCKER" push "$dest"
      echo "pushed $dest"
    done
  done
}

case "${1:-}" in
  smoke) [ $# -eq 2 ] || die "usage: smoke LOCAL_TAG"; smoke "$2" ;;
  tags) [ $# -eq 1 ] || die "usage: tags"; tags ;;
  publish) [ $# -eq 2 ] || die "usage: publish LOCAL_TAG"; publish "$2" ;;
  *) sed -n '2,4p' "${BASH_SOURCE[0]}" | sed 's/^# //' >&2; exit 64 ;;
esac

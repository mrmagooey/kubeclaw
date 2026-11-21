#!/bin/sh
# e2e/cargo-fresh.sh -- used only inside e2e/images.Dockerfile builder stages
# (cwd /build, persistent target cache mounted at /build/target).
#
# Make cargo's mtime freshness depend on CONTENT, not on host mtimes:
#   prepare: hash every source file; set all mtimes to a fixed old instant
#            (nothing can look newer than a cached artifact); then touch to
#            "now" only files whose hash is new/changed vs the list recorded
#            by the last SUCCESSFUL build (all files if there is no list).
#            `prepare` CONSUMES the stored list (moves it aside and deletes it):
#            if this run never reaches `commit` (failed build), the next run
#            finds no list and touches everything, so artifacts compiled from a
#            failed build's sources can never be mistaken for fresh after a revert.
#   commit : record the new list (run only after cargo build succeeded, in the
#            same && chain). The target mount is sharing=locked, so the
#            read-modify-write is safe; each libc flavour has its own list.
#            The list is PER CARGO PROFILE (CARGO_FRESH_PROFILE, else the Dockerfile
#            build arg KUBECLAW_E2E_CARGO_PROFILE, else release; the
#            release list keeps its old name): the profiles share one target cache,
#            and a list committed by an e2e-profile build says nothing about how
#            current target/release is, so one shared list would let a release build
#            after an e2e build reuse release artifacts of older sources.
# The lists are sorted by whole line (LC_ALL=C), as comm requires.
# Deleted/renamed files need no handling: cargo's dep-info treats a missing
# file as dirty.
set -eu
SRC="Cargo.toml Cargo.lock crates reference conformance"
PROFILE=${CARGO_FRESH_PROFILE:-${KUBECLAW_E2E_CARGO_PROFILE:-release}}
case "$PROFILE" in
  release) LIST=target/.kubeclaw-src.sums ;;
  *[!A-Za-z0-9_-]*|'') echo "cargo-fresh: bad profile name '$PROFILE'" >&2; exit 2 ;;
  *) LIST=target/.kubeclaw-src.$PROFILE.sums ;;
esac
NEW=${CARGO_FRESH_NEW:-/tmp/new.sums}
OLD=${NEW%.sums}.old.sums

case "${1:-}" in
  prepare)
    # shellcheck disable=SC2086
    if find $SRC -type f | grep -q '[[:space:]]'; then
      echo "cargo-fresh: whitespace in a source path is unsupported" >&2; exit 1
    fi
    # shellcheck disable=SC2038,SC2086 # whitespace in paths is rejected above
    find $SRC -type f | xargs sha256sum | LC_ALL=C sort > "$NEW"
    cut -c67- "$NEW" | xargs touch -d '2000-01-01 00:00:00'
    rm -f "$OLD"
    if [ -f "$LIST" ]; then
      mv "$LIST" "$OLD"
      LC_ALL=C comm -13 "$OLD" "$NEW" | cut -c67- | xargs -r touch
    else
      cut -c67- "$NEW" | xargs touch
    fi
    ;;
  commit) cp "$NEW" "$LIST" ;;
  *) echo "usage: $0 prepare|commit" >&2; exit 2 ;;
esac

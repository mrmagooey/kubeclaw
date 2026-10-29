#!/usr/bin/env bash
# Runs `cargo test --no-fail-fast` under a flock, so a second suite launched
# on this machine while one is already running waits its turn instead of
# interleaving with it. `--no-fail-fast` is added unless the caller already
# passed it (before any `--`): without it cargo stops at the first failing
# test binary and silently skips the rest, so one known flake hides every
# binary after it.
#
# Belt-and-braces, not the actual fix: Fixes 1-3 (spawn_server binding its
# own listener, run_channel_suite_on taking a pre-bound listener, the
# reference adapter reporting its bound address) already make concurrent
# `cargo test --workspace` runs safe by removing the port-rebinding races.
# This lock exists because the e2e suite (e2e/) still shares one
# `kubeclaw-e2e` cluster namespace across runs, which this script cannot
# fix -- it just keeps two developers on one machine from corrupting each
# other's cluster state.
set -euo pipefail
extra=(--no-fail-fast)
for a in "$@"; do
  [ "$a" = "--" ] && break
  [ "$a" = "--no-fail-fast" ] && { extra=(); break; }
done
exec flock /tmp/kubeclaw-test.lock cargo test ${extra[@]+"${extra[@]}"} "$@"

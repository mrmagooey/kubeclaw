#!/usr/bin/env bash
# scripts/tests/ci_test.sh - self-test of scripts/ci.sh (spec docs/specs/2026-11-29-v2-ci-and-doc-tests.md C2).
# No cargo build, no network: it checks --list, the refusal of unknown jobs and bad shard arguments, that the shard plan
# partitions crates/coordinator/tests/*.rs exactly, and that the build-trimming env lives in ci.sh and not in scripts/test.sh.
set -uo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
CI="$ROOT/scripts/ci.sh"
T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
FAILS=0
# This test runs under `ci.sh docs`, and on a GitHub runner that already has GITHUB_ACTIONS=true and, from the outer ci.sh's
# own failure-annotation re-run, CI_SH_TEEING=1 (which would make every nested ci.sh skip its tee and annotate nothing). Each
# check below sets what it needs itself.
unset GITHUB_ACTIONS CI_SH_TEEING

ok()   { echo "ok   - $1"; }
bad()  { echo "FAIL - $1"; FAILS=$((FAILS+1)); }
check() { # check DESC EXIT-CODE
  if [ "$2" = 0 ]; then ok "$1"; else bad "$1"; fi
}

# --list: non-empty, stable, the eight jobs
"$CI" --list > "$T/l1"; echo $? > "$T/rc"; "$CI" --list > "$T/l2"
check "--list exits 0" "$(cat "$T/rc")"
[ -s "$T/l1" ]; check "--list is non-empty" $?
cmp -s "$T/l1" "$T/l2"; check "--list is stable" $?
for j in lint test-core test-coordinator-lib test-coordinator-it docs backup-scripts packaging conformance-envoy; do
  grep -qx "$j" "$T/l1"; check "--list names $j" $?
done

# conformance-envoy without docker on PATH: a failure naming docker, never a skip (bash and coreutils-free stub PATH)
mkdir -p "$T/nodocker"
PATH="$T/nodocker" /bin/bash "$CI" conformance-envoy > "$T/o" 2> "$T/e"; rc=$?
[ "$rc" != 0 ]; check "conformance-envoy without docker exits non-zero" $?
grep -qi "docker" "$T/e"; check "conformance-envoy without docker names docker" $?

# the workflow runs the job on a line of its own
grep -q 'run: scripts/ci.sh conformance-envoy$' "$ROOT/.github/workflows/ci.yml"; check "the workflow runs scripts/ci.sh conformance-envoy" $?
grep -q '^  conformance-envoy:' "$ROOT/.github/workflows/ci.yml"; check "the workflow has a job of its own for it" $?

# unknown job: exit 2 and the list on stderr
"$CI" no-such-job > "$T/o" 2> "$T/e"; rc=$?
[ "$rc" = 2 ]; check "an unknown job exits 2" $?
grep -q "test-core" "$T/e"; check "an unknown job prints the accepted list" $?
"$CI" > /dev/null 2>&1; [ $? = 2 ]; check "no argument exits 2" $?

# shard plan against a fresh listing
# The shards partition every integration test file except docs_*.rs (the docs job runs those): checked below against $T/files,
# the non-docs listing, and here as shards + docs stems == all files, disjoint.
ls "$ROOT"/crates/coordinator/tests/*.rs | xargs -n1 basename | sed 's/\.rs$//' | LC_ALL=C sort > "$T/allfiles"
grep '^docs_' "$T/allfiles" > "$T/docsfiles"; grep -v '^docs_' "$T/allfiles" > "$T/files"
[ -s "$T/files" ]; check "the integration test listing is non-empty ($(wc -l < "$T/files") non-docs files)" $?
[ -s "$T/docsfiles" ]; check "there are coordinator docs_*.rs files ($(wc -l < "$T/docsfiles"))" $?
"$CI" test-coordinator-it --plan 4 | cut -f2 > "$T/sharded"
( source "$CI"; docs_it_stems ) > "$T/docsrun"
cmp -s "$T/docsrun" "$T/docsfiles"; check "the docs job's coordinator stems are exactly docs_*.rs" $?
[ -z "$(LC_ALL=C comm -12 <(LC_ALL=C sort "$T/sharded") "$T/docsrun")" ]; check "no docs_* stem is in a shard (disjoint)" $?
cat "$T/sharded" "$T/docsrun" | LC_ALL=C sort > "$T/union"
cmp -s "$T/union" "$T/allfiles"; check "shards + coordinator docs stems == every integration test file, each once" $?
"$CI" test-coordinator-it --plan 4 > "$T/plan4"
cut -f2 "$T/plan4" | LC_ALL=C sort > "$T/planned"
cmp -s "$T/files" "$T/planned"; check "the n=4 plan covers every integration test file exactly once" $?
sizes="$(cut -f1 "$T/plan4" | sort | uniq -c | awk '{print $1}')"
[ "$(echo "$sizes" | wc -l)" = 4 ]; check "all 4 shards are non-empty" $?
min="$(echo "$sizes" | sort -n | head -1)"; max="$(echo "$sizes" | sort -n | tail -1)"
[ $((max - min)) -le 1 ]; check "shard sizes differ by at most 1 ($min..$max)" $?
for n in 1 2 3 4 5 6 7 8; do
  "$CI" test-coordinator-it --plan "$n" > "$T/p$n"
  cut -f2 "$T/p$n" | LC_ALL=C sort > "$T/s$n"
  cmp -s "$T/files" "$T/s$n"; check "the n=$n plan is a partition" $?
done
# the rule itself: shard k holds sorted indices i with i % n == k-1
# the plan lists shard 1 first; its first stem is the first sorted stem
[ "$(head -1 "$T/plan4" | cut -f2)" = "$(head -1 "$T/files")" ]; check "shard 1 starts with the first sorted stem" $?
[ "$(sed -n 1p "$T/files")" = "$(awk -F'\t' '$1==1{print $2}' "$T/plan4" | head -1)" ] && \
[ "$(sed -n 5p "$T/files")" = "$(awk -F'\t' '$1==1{print $2}' "$T/plan4" | sed -n 2p)" ]; check "shard 1 holds indices 0, 4, ..." $?
[ "$(sed -n 2p "$T/files")" = "$(awk -F'\t' '$1==2{print $2}' "$T/plan4" | head -1)" ]; check "shard 2 starts at index 1" $?

# bad shard arguments are refused (exit 2) before anything is built
for a in 0/4 5/4 a/b 1/17 1/0 4 1/ /4 -1/4 1/4/2 ""; do
  "$CI" test-coordinator-it "$a" > /dev/null 2>&1; rc=$?
  [ "$rc" = 2 ]; check "test-coordinator-it '$a' is refused (exit $rc)" $?
done
"$CI" test-coordinator-it > /dev/null 2>&1; [ $? = 2 ]; check "test-coordinator-it with no argument is refused" $?
"$CI" test-coordinator-it --plan 0 > /dev/null 2>&1; [ $? = 2 ]; check "--plan 0 is refused" $?
"$CI" lint --bogus > /dev/null 2>&1; [ $? = 2 ]; check "lint --bogus is refused" $?

# the env exports live in ci.sh only
for v in CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0 'CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"'; do
  grep -qF "export $v" "$CI"; check "ci.sh exports $v" $?
  ! grep -qF "${v%%=*}" "$ROOT/scripts/test.sh"; check "scripts/test.sh does not mention ${v%%=*}" $?
done
! grep -rlE 'CARGO_PROFILE_(DEV|TEST)_DEBUG|CARGO_INCREMENTAL' "$ROOT"/e2e/*.sh "$ROOT"/e2e/*Dockerfile "$ROOT"/Dockerfile* 2>/dev/null | grep -q .; check "no e2e script or image build sets the trimmed profile" $?

# the baselines exist, carry a header and the shrink-only statement
for f in fmt-baseline.txt clippy-baseline.txt; do
  head -1 "$ROOT/scripts/$f" | grep -q '^#'; check "$f starts with a header comment" $?
  grep -q 'only ever shrink' "$ROOT/scripts/$f"; check "$f says it should only shrink" $?
done

# fmt_relative: cargo fmt prints canonical paths; ROOT reached through a symlink must still keep them (and a path outside
# the root must fail, not vanish). Sourced in a subshell: ci.sh defines its functions and returns before the dispatch.
mkdir -p "$T/real/src"; ln -s "$T/real" "$T/link"
real="$(cd "$T/real" && pwd -P)"
printf '%s\n' "$real/src/a.rs" "$real/b.rs" > "$T/canon"
( source "$CI"; fmt_relative "$T/link" ) < "$T/canon" > "$T/rel" 2> "$T/relerr"; rc=$?
[ "$rc" = 0 ]; check "fmt_relative with a symlinked root exits 0 (exit $rc)" $?
[ "$(cat "$T/rel")" = "$(printf 'src/a.rs\nb.rs')" ]; check "fmt_relative with a symlinked root keeps every canonical path" $?
printf '%s\n' "$real/src/a.rs" "/elsewhere/c.rs" | ( source "$CI"; fmt_relative "$T/link" ) > "$T/rel" 2> "$T/relerr"; rc=$?
[ "$rc" != 0 ]; check "fmt_relative fails for a path outside the root" $?
grep -q "/elsewhere/c.rs" "$T/relerr"; check "fmt_relative names the path outside the root" $?

# fmt_classify: exit 1 with paths and a clean stderr is "files differ"; an error on stderr, exit 1 with no path, or another
# exit status is a failure (rustfmt prints no path at all when a file does not parse).
classify() { ( source "$CI"; fmt_classify "$1" "$2" "$3" test ) > "$T/clout" 2>&1; }
: > "$T/empty"; echo "$real/src/a.rs" > "$T/paths"
printf 'error: this file contains an unclosed delimiter\nError writing files: failed to resolve mod `b`\n' > "$T/perr"
classify 0 "$T/empty" "$T/empty"; check "fmt_classify: exit 0 is clean" $?
classify 1 "$T/paths" "$T/empty"; check "fmt_classify: exit 1 with paths is differences, not an error" $?
! classify 1 "$T/empty" "$T/perr"; check "fmt_classify: a parse error fails" $?
grep -q 'unclosed delimiter' "$T/clout"; check "fmt_classify shows the error message" $?
! classify 1 "$T/paths" "$T/perr"; check "fmt_classify: an error fails even with paths listed" $?
! classify 1 "$T/empty" "$T/empty"; check "fmt_classify: exit 1 with no path and no message fails" $?
! classify 101 "$T/empty" "$T/empty"; check "fmt_classify: another exit status fails" $?

# lint --update must refuse, leaving both baselines and no temp file behind, when cargo fails (a stub cargo on PATH:
# nothing is built). The stub fails fmt with a parse error and clippy with exit 101.
mkdir -p "$T/bin"
cat > "$T/bin/cargo" <<'STUB'
#!/usr/bin/env bash
echo "error: this file contains an unclosed delimiter" >&2
exit 1
STUB
chmod +x "$T/bin/cargo"
cp "$ROOT/scripts/fmt-baseline.txt" "$T/fmt-before"; cp "$ROOT/scripts/clippy-baseline.txt" "$T/clippy-before"
PATH="$T/bin:$PATH" "$CI" lint --update > "$T/upd" 2>&1; rc=$?
[ "$rc" != 0 ]; check "lint --update fails when cargo fails (exit $rc)" $?
grep -q 'REFUSED' "$T/upd"; check "lint --update says it refused" $?
cmp -s "$T/fmt-before" "$ROOT/scripts/fmt-baseline.txt" && cmp -s "$T/clippy-before" "$ROOT/scripts/clippy-baseline.txt"
check "a refused lint --update leaves both baselines unchanged" $?
! ls -A "$ROOT/scripts" | grep -q '^\.\(fmt\|clippy\)-baseline\.'; check "a refused lint --update leaves no temp baseline behind" $?
PATH="$T/bin:$PATH" "$CI" lint > "$T/chk" 2>&1; rc=$?
[ "$rc" != 0 ] && grep -q 'unclosed delimiter' "$T/chk"; check "lint fails and shows the error when cargo fmt errors" $?

# Failure annotations: only with GITHUB_ACTIONS=true, a stub cargo that fails like a test run (nothing is built).
cat > "$T/bin/cargo" <<'STUB'
#!/usr/bin/env bash
printf 'test a::b ... FAILED\nthread '"'"'a::b'"'"' panicked at x.rs:3:5:\nboom\ntest result: FAILED. 0 passed; 1 failed\n'
exit 101
STUB
GITHUB_ACTIONS=true PATH="$T/bin:$PATH" "$CI" test-coordinator-lib > "$T/ann" 2>&1; rc=$?
[ "$rc" = 101 ]; check "a failing job keeps its exit status under GITHUB_ACTIONS (exit $rc)" $?
grep -q '^::error::test result: FAILED' "$T/ann"; check "annotation: test result: FAILED line" $?
grep -q '^::error::failed tests: a::b' "$T/ann"; check "annotation: failed test name" $?
grep -q '^::error::thread .a::b. panicked at x.rs:3:5:%0Aboom' "$T/ann"; check "annotation: panic and its message" $?
[ "$(grep -c '^::error::' "$T/ann")" -le 10 ]; check "at most 10 annotations" $?
PATH="$T/bin:$PATH" "$CI" test-coordinator-lib > "$T/noann" 2>&1
! grep -q '^::error::' "$T/noann"; check "no annotations without GITHUB_ACTIONS" $?

# A hung test binary: each coordinator integration test binary runs under a time limit. A stub cargo builds instantly; the binaries
# named in STUB_HANG hang in a child process (STUB_IGNORE_TERM: also ignoring TERM, so only the KILL after -k ends them), those
# named in STUB_FAIL exit 101, the rest pass. The limit is cut to 2 s and the kill grace to 1 s. Shard 1/8 supplies the stems.
mapfile -t its < <("$CI" test-coordinator-it --plan 8 | awk -F'\t' '$1 == 1 { print $2 }')
[ "${#its[@]}" -ge 5 ]; check "shard 1/8 has at least 5 binaries for the hang checks (${#its[@]})" $?
cat > "$T/bin/cargo" <<'STUB'
#!/usr/bin/env bash
case "$*" in *--no-run*) exit 0 ;; esac
stem=""
while [ $# -gt 0 ]; do [ "$1" = --test ] && stem="$2"; shift; done
echo "$stem" >> "$STUB_DIR/ran"
case ",${STUB_HANG:-}," in
  *",$stem,"*)
    [ -z "${STUB_IGNORE_TERM:-}" ] || trap '' TERM
    sleep 300 &
    echo $! >> "$STUB_DIR/pids"
    wait ;;
esac
case ",${STUB_FAIL:-}," in *",$stem,"*) echo "test result: FAILED. 0 passed; 1 failed"; exit 101 ;; esac
echo "test result: ok. 1 passed"
STUB
chmod +x "$T/bin/cargo"
# dead PID: gone, or a zombie nobody reaped (state Z, e.g. when PID 1 does not reap), polled for up to 5 s
is_dead() {
  local i st
  for i in $(seq 1 50); do
    st="$(ps -o stat= -p "$1" 2> /dev/null | tr -d ' ')"
    case "$st" in ""|Z*) return 0 ;; esac
    sleep 0.1
  done
  return 1
}
hang_run() { # hang_run <out> [env assignments...]: shard 1/8 with a fresh stub state dir
  local out="$1"; shift
  rm -rf "$T/stub"; mkdir -p "$T/stub"; : > "$T/stub/ran"; : > "$T/stub/pids"
  env STUB_DIR="$T/stub" CI_IT_BINARY_TIMEOUT=2 CI_IT_KILL_GRACE=1 PATH="$T/bin:$PATH" "$@" "$CI" test-coordinator-it 1/8 > "$out" 2>&1
}

hang_run "$T/hang" GITHUB_ACTIONS=true STUB_HANG="${its[0]}"; rc=$?
[ "$rc" != 0 ]; check "a hung test binary fails the step (exit $rc)" $?
grep -q "^::error::test binary ${its[0]} timed out after 2s" "$T/hang"; check "a hung test binary is named in an annotation" $?
grep -q "test binary ${its[0]} finished in" "$T/hang"; check "each test binary's elapsed time is printed" $?
is_dead "$(head -n 1 "$T/stub/pids")"; check "the time limit kills the child process of the hung binary" $?
[ "$(wc -l < "$T/stub/ran")" = "${#its[@]}" ]; check "one timeout does not stop the remaining binaries" $?
grep -q "^::error::failed test binaries: ${its[0]}" "$T/hang"; check "the failed binaries are annotated" $?

hang_run "$T/hang2" STUB_HANG="${its[0]}"; rc=$?
[ "$rc" != 0 ] && grep -q "TIMED OUT" "$T/hang2" && ! grep -q '^::error::' "$T/hang2"
check "without GITHUB_ACTIONS a hung binary still fails and is named, without annotations" $?

# A binary that ignores TERM is ended by the KILL (exit 137) and still counted as a timeout.
hang_run "$T/hang3" GITHUB_ACTIONS=true STUB_HANG="${its[0]}" STUB_IGNORE_TERM=1; rc=$?
[ "$rc" != 0 ] && grep -q "^::error::test binary ${its[0]} timed out" "$T/hang3" && grep -q "(exit 137)" "$T/hang3"
check "a binary that ignores TERM is killed after the grace and reported as timed out" $?
is_dead "$(head -n 1 "$T/stub/pids")"; check "the TERM-ignoring child is dead afterwards" $?

# A failing binary (101) next to a hang: both are reported, and the later binaries still ran.
hang_run "$T/mix" GITHUB_ACTIONS=true STUB_HANG="${its[1]}" STUB_FAIL="${its[0]}"; rc=$?
[ "$rc" != 0 ]; check "a failure next to a hang fails the step" $?
[ "$(wc -l < "$T/stub/ran")" = "${#its[@]}" ]; check "the binaries after a failure and a hang still ran" $?
grep -q "failed test binaries: ${its[0]} ${its[1]}" "$T/mix" && ! grep -q "TIMED OUT.*${its[0]}" "$T/mix"
check "the failure is listed without being called a timeout" $?
! grep -q "cut short" "$T/mix"; check "one timeout does not cut the shard short" $?

# Two timeouts stop the shard: the rest is not run, and says so.
hang_run "$T/cut" GITHUB_ACTIONS=true STUB_HANG="${its[0]},${its[1]}"; rc=$?
[ "$rc" != 0 ]; check "two timeouts fail the step" $?
[ "$(wc -l < "$T/stub/ran")" = 2 ]; check "after two timeouts no further binary runs" $?
grep -q "^::error::shard 1/8 cut short after 2 timed-out test binaries" "$T/cut" && grep -q "${its[2]}" "$T/cut"
check "the cut-short shard is annotated and names what did not run" $?
hang_run "$T/cut2" CI_IT_MAX_TIMEOUTS=1 STUB_HANG="${its[0]}"; rc=$?
[ "$rc" != 0 ] && [ "$(wc -l < "$T/stub/ran")" = 1 ]; check "CI_IT_MAX_TIMEOUTS=1 stops after the first timeout" $?

# CI_IT_BINARY_TIMEOUT is validated; 0 disables the limit.
for bad in abc -1 1.5 1000; do
  hang_run "$T/bad" CI_IT_BINARY_TIMEOUT="$bad"; rc=$?
  [ "$rc" = 2 ] && grep -q "CI_IT_BINARY_TIMEOUT" "$T/bad"; check "CI_IT_BINARY_TIMEOUT='$bad' is refused with exit 2 (exit $rc)" $?
done
hang_run "$T/zero" CI_IT_BINARY_TIMEOUT=0; rc=$?
[ "$rc" = 0 ]; check "CI_IT_BINARY_TIMEOUT=0 runs without a limit (exit $rc)" $?

# TERM sent to ci.sh reaches the tests, although timeout runs them in its own process group.
rm -rf "$T/stub"; mkdir -p "$T/stub"; : > "$T/stub/ran"; : > "$T/stub/pids"
STUB_DIR="$T/stub" STUB_HANG="${its[0]}" PATH="$T/bin:$PATH" "$CI" test-coordinator-it 1/8 > "$T/sig" 2>&1 &
cpid=$!
for i in $(seq 1 100); do [ -s "$T/stub/pids" ] && break; sleep 0.1; done
kill -TERM "$cpid"; wait "$cpid"; rc=$?
[ "$rc" = 143 ]; check "TERM to ci.sh ends it with 143 (exit $rc)" $?
is_dead "$(head -n 1 "$T/stub/pids")"; check "TERM to ci.sh also ends the running test binary" $?
[ "$(wc -l < "$T/stub/ran")" = 1 ]; check "TERM to ci.sh does not start the next binary" $?

# LC_ALL=C is scoped to sort/comm, not exported to every cargo child
! grep -qE '^[[:space:]]*export LC_ALL' "$CI"; check "ci.sh does not export LC_ALL globally" $?

echo
if [ "$FAILS" = 0 ]; then echo "ci_test: all ok"; else echo "ci_test: $FAILS FAILED"; exit 1; fi

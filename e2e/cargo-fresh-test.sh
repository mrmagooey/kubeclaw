#!/bin/bash
# Tests e2e/cargo-fresh.sh prepare/commit semantics by mtime. No Docker needed.
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
SCRIPT=${CARGO_FRESH_SCRIPT:-$HERE/cargo-fresh.sh}
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
cd "$T"
export CARGO_FRESH_NEW="$T/new.sums"
mkdir -p target crates reference conformance
echo a > Cargo.toml; echo b > Cargo.lock
FILES=(Cargo.toml Cargo.lock)
for i in $(seq 1 28); do
  case $((i % 3)) in 0) d=crates/c$i/src;; 1) d=reference/r$i;; *) d=conformance/k$i;; esac
  mkdir -p "$d"; echo "content $i" > "$d/f$i.rs"; FILES+=("$d/f$i.rs")
done
fresh() { sh "$SCRIPT" prepare; }
# Echo files whose mtime is newer than 2000 (i.e. touched).
touched() { local f; for f in "${FILES[@]}"; do [ "$(stat -c %Y "$f")" -gt 1000000000 ] && echo "$f"; done | sort || true; }
fail=0
check() { # name expected actual
  if [ "$2" = "$3" ]; then echo "PASS $1"; else echo "FAIL $1"; echo "  expected: $(echo "$2" | tr '\n' ' ')"; echo "  actual:   $(echo "$3" | tr '\n' ' ')"; fail=1; fi
}
ALL=$(printf '%s\n' "${FILES[@]}" | sort)

fresh; check "a: first run touches all" "$ALL" "$(touched)"
sh "$SCRIPT" commit
fresh; check "b: no change touches none" "" "$(touched)"
sh "$SCRIPT" commit
for f in "${FILES[@]}"; do
  echo "changed $RANDOM" >> "$f"
  fresh; check "c: single change $f" "$f" "$(touched)"
  sh "$SCRIPT" commit
done
# d: failed build then revert
F=${FILES[5]}
fresh; sh "$SCRIPT" commit            # list X
cp "$F" "$T/saved"
echo changed-Y >> "$F"
fresh                                 # Y prepared; build "fails": no commit
cp "$T/saved" "$F"                    # revert to X
fresh; check "d: revert after failed build touches all" "$ALL" "$(touched)"
# e: the lists are per cargo profile. A release build at S, a change, an e2e build at S' (which commits S'), then a
# release build at S' must still touch the changed file: with one shared list it would look current and reuse release
# artifacts compiled from S.
F=${FILES[7]}
CARGO_FRESH_PROFILE=release fresh; CARGO_FRESH_PROFILE=release sh "$SCRIPT" commit
echo changed-for-e2e >> "$F"
CARGO_FRESH_PROFILE=e2e fresh; CARGO_FRESH_PROFILE=e2e sh "$SCRIPT" commit
CARGO_FRESH_PROFILE=release fresh; check "e: another profile's commit does not make release current" "$F" "$(touched)"
CARGO_FRESH_PROFILE=release sh "$SCRIPT" commit
CARGO_FRESH_PROFILE=e2e fresh; check "e: and e2e is still current" "" "$(touched)"
CARGO_FRESH_PROFILE=e2e sh "$SCRIPT" commit
# f: the release list keeps its pre-profile name (an existing cache stays incremental); the Dockerfile arg is honoured.
names=no; if [ -f target/.kubeclaw-src.sums ] && [ -f target/.kubeclaw-src.e2e.sums ]; then names=yes; fi
check "f: list names" yes "$names"
KUBECLAW_E2E_CARGO_PROFILE=e2e fresh; check "f: KUBECLAW_E2E_CARGO_PROFILE selects the e2e list" "" "$(touched)"
refused=no; CARGO_FRESH_PROFILE='a/b' sh "$SCRIPT" prepare 2>/dev/null || refused=yes
check "f: a bad profile name is refused" yes "$refused"
exit $fail

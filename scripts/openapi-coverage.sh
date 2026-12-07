#!/usr/bin/env bash
# scripts/openapi-coverage.sh - which declared operations no coordinator route test ever saw answer a VALIDATED success.
#
# The test-only traffic layer (crates/coordinator/src/admin/openapi/check.rs) appends "METHOD route-template status" for every
# validated 2xx exchange to <target>/openapi-coverage/<test binary>-<pid>.txt. This script aggregates those files and compares them
# with the operations of docs/openapi.json:
#
#   - prints the declared operations with NO validated 2xx;
#   - exits 1 when one of them is not on crates/coordinator/tests/openapi_uncovered.txt ("METHOD /path | reason", one per line;
#     the operations that legitimately have none in the route tests: needs Kubernetes, needs a secret backend, always 503 there);
#   - exits 1 when a listed operation IS covered (a stale entry) or is not a declared operation;
#   - exits 2 when there are no coverage files (run the tests first).
#
# Run it after the coordinator's integration tests ran in the SAME target directory, e.g.
#   rm -rf target/openapi-coverage
#   cargo test -j 2 -p kubeclaw-coordinator --lib --bins && cargo test -j 2 -p kubeclaw-coordinator --test <each integration test>
#   scripts/openapi-coverage.sh
# It is not a scripts/ci.sh job: CI shards the integration tests across runners, so no single runner sees every file.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
cd "$ROOT"
TARGET="${CARGO_TARGET_DIR:-$(cargo metadata --format-version 1 --no-deps | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')}"
exec python3 - "$TARGET/openapi-coverage" docs/openapi.json crates/coordinator/tests/openapi_uncovered.txt <<'PY'
import glob, json, os, re, sys

cov_dir, doc_path, list_path = sys.argv[1:4]
ops = set()
for path, item in json.load(open(doc_path))["paths"].items():
    for method in item:
        ops.add((method.upper(), re.sub(r"\{(\w+)\}", r":\1", path)))

covered = set()
files = glob.glob(os.path.join(cov_dir, "*.txt"))
for name in files:
    for line in open(name):
        parts = line.split()
        if len(parts) == 3 and parts[2].startswith("2"):
            covered.add((parts[0], parts[1]))
if not files:
    print(f"no coverage files in {cov_dir}: run the coordinator tests first", file=sys.stderr)
    sys.exit(2)

listed = {}
for n, line in enumerate(open(list_path), 1):
    line = line.strip()
    if not line or line.startswith("#"):
        continue
    head, sep, reason = line.partition("|")
    parts = head.split()
    if len(parts) != 2 or not sep or not reason.strip():
        print(f"{list_path}:{n}: expected `METHOD /path | reason`", file=sys.stderr)
        sys.exit(1)
    listed[(parts[0], parts[1])] = reason.strip()

uncovered = sorted(ops - covered)
unlisted = [o for o in uncovered if o not in listed]
stale = sorted(o for o in listed if o in covered)
unknown = sorted(o for o in listed if o not in ops)
print(f"operations {len(ops)}, with a validated 2xx {len(ops & covered)}, without {len(uncovered)} (listed {len(uncovered) - len(unlisted)})")
for o in uncovered:
    print(f"  no validated 2xx: {o[0]} {o[1]}" + ("" if o in listed else "   <- NOT LISTED"))
bad = False
for o in unlisted:
    print(f"error: {o[0]} {o[1]} has no validated 2xx and is not on {list_path}: add a route test or list it with a reason", file=sys.stderr)
    bad = True
for o in stale:
    print(f"error: {o[0]} {o[1]} is on {list_path} but a test covers it: remove the entry", file=sys.stderr)
    bad = True
for o in unknown:
    print(f"error: {o[0]} {o[1]} is on {list_path} but is not a declared operation", file=sys.stderr)
    bad = True
sys.exit(1 if bad else 0)
PY

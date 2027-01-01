#!/usr/bin/env bash
# scripts/tests/ci_images_test.sh - self-test of scripts/ci-images.sh (the non-action steps of .github/workflows/images.yml).
# No Docker, no network: a stub docker records its calls and answers as told.
set -uo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
S="$ROOT/scripts/ci-images.sh"
T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
FAILS=0
unset GITHUB_REF GITHUB_SHA IMAGE_PREFIX

ok()   { echo "ok   - $1"; }
bad()  { echo "FAIL - $1"; FAILS=$((FAILS+1)); }
check() { if [ "$2" = 0 ]; then ok "$1"; else bad "$1"; fi; }

# Stub: logs argv; `run ... bogus-subcommand` prints $STUB_RUN_ERR to stderr and exits $STUB_RUN_RC; `manifest inspect` exits
# $STUB_MANIFEST_RC; everything else exits 0.
cat > "$T/docker" <<'STUB'
#!/usr/bin/env bash
echo "$*" >> "$STUB_LOG"
case "$1" in
  run) if [ "${*: -1}" = bogus-subcommand ]; then echo "${STUB_RUN_ERR:-}" >&2; exit "${STUB_RUN_RC:-2}"; fi; exit "${STUB_HELP_RC:-0}" ;;
  manifest) exit "${STUB_MANIFEST_RC:-1}" ;;
esac
exit 0
STUB
chmod +x "$T/docker"
export DOCKER="$T/docker" STUB_LOG="$T/log"
APP="$(awk -F: '$1=="appVersion" {gsub(/["'"'"' \r]/,"",$2); print $2; exit}' "$ROOT/charts/kubeclaw/Chart.yaml")"
SHA=0123456789abcdef0123456789abcdef01234567

# tags
out="$(GITHUB_REF=refs/heads/main GITHUB_SHA=$SHA "$S" tags)"
[ "$out" = "$(printf 'main\nsha-0123456789ab')" ]; check "main gives main and sha-<12>" $?
GITHUB_REF=refs/heads/main GITHUB_SHA=abc "$S" tags >/dev/null 2>&1; [ $? -ne 0 ]; check "main with a short sha fails" $?
out="$(GITHUB_REF=refs/tags/v$APP "$S" tags)"
[ "$out" = "$APP" ]; check "v<appVersion> gives the version" $?
GITHUB_REF=refs/tags/v99.0.0 "$S" tags >/dev/null 2>&1; [ $? -ne 0 ]; check "a tag that differs from appVersion fails" $?
GITHUB_REF=refs/tags/v1.2 "$S" tags >/dev/null 2>&1; [ $? -ne 0 ]; check "a tag that is not vX.Y.Z fails" $?
GITHUB_REF=refs/heads/other "$S" tags >/dev/null 2>&1; [ $? -ne 0 ]; check "another branch fails" $?
GITHUB_REF=refs/pull/1/merge "$S" tags >/dev/null 2>&1; [ $? -ne 0 ]; check "a pull request ref fails" $?

# smoke
: > "$T/log"
STUB_RUN_ERR="error: unknown subcommand: bogus-subcommand" "$S" smoke ci >/dev/null 2>&1; check "smoke passes when both reject and store --help works" $?
grep -q -- '--entrypoint kubeclaw-store kubeclaw-operator:ci --help' "$T/log"; check "smoke runs kubeclaw-store --help in the operator image" $?
STUB_RUN_ERR="error: unknown subcommand" STUB_RUN_RC=0 "$S" smoke ci >/dev/null 2>&1; [ $? -ne 0 ]; check "an unknown subcommand that exits 0 fails" $?
STUB_RUN_ERR="panic" "$S" smoke ci >/dev/null 2>&1; [ $? -ne 0 ]; check "a rejection without 'unknown subcommand' fails" $?
STUB_RUN_ERR="unknown subcommand" STUB_HELP_RC=1 "$S" smoke ci >/dev/null 2>&1; [ $? -ne 0 ]; check "a failing kubeclaw-store --help fails" $?

# publish
: > "$T/log"
IMAGE_PREFIX=ghcr.io/o GITHUB_REF=refs/heads/main GITHUB_SHA=$SHA "$S" publish ci >/dev/null 2>&1; check "publish on main exits 0" $?
for n in broker coordinator operator; do
  for t in main sha-0123456789ab; do
    grep -qx "tag kubeclaw-$n:ci ghcr.io/o/kubeclaw-$n:$t" "$T/log" && grep -qx "push ghcr.io/o/kubeclaw-$n:$t" "$T/log"
    check "main pushes kubeclaw-$n:$t" $?
  done
done
! grep -q '^manifest' "$T/log"; check "main never asks the registry (rolling tags are overwritten)" $?
: > "$T/log"
IMAGE_PREFIX=ghcr.io/o GITHUB_REF=refs/tags/v$APP STUB_MANIFEST_RC=1 "$S" publish ci >/dev/null 2>&1
[ "$(grep -c '^push ' "$T/log")" = 3 ] && grep -qx "push ghcr.io/o/kubeclaw-coordinator:$APP" "$T/log"; check "a new version tag is pushed for all three" $?
: > "$T/log"
IMAGE_PREFIX=ghcr.io/o GITHUB_REF=refs/tags/v$APP STUB_MANIFEST_RC=0 "$S" publish ci >/dev/null 2>&1; check "an existing version tag exits 0" $?
! grep -q '^push ' "$T/log" && ! grep -q '^tag ' "$T/log"; check "an existing version tag is never overwritten" $?
: > "$T/log"
IMAGE_PREFIX=ghcr.io/o GITHUB_REF=refs/tags/v99.0.0 "$S" publish ci >/dev/null 2>&1; [ $? -ne 0 ]; check "publish of a mismatched tag fails" $?
! grep -q '^push ' "$T/log"; check "and pushes nothing" $?
GITHUB_REF=refs/heads/main GITHUB_SHA=$SHA "$S" publish ci >/dev/null 2>&1; [ $? -ne 0 ]; check "publish without IMAGE_PREFIX fails" $?
"$S" >/dev/null 2>&1; [ $? = 64 ]; check "no subcommand is a usage error" $?

echo "$FAILS failure(s)"
[ "$FAILS" = 0 ]

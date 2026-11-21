#!/usr/bin/env bash
# e2e/gate/refresh-baseline.sh SUMMARY.txt -- rewrite e2e/gate/baseline-durations.txt from a gate summary.txt.
#
#   e2e/gate/refresh-baseline.sh /tmp/kubeclaw-gate-.../summary.txt
#
# File format (unchanged): "<seconds, 2 decimals> <stem> <n>" sorted slowest first, where n = passed + failed + ignored of that run.
# Per stem the LAST attempt whose status is ok or FLAKY_LOAD is used (a stem with only failed attempts keeps its old line, as does a
# stem absent from the summary). If that attempt was a partial retry (retry=partial, see gate.sh) its secs cover only the rerun, so the
# seconds of the attempts since the last whole-file attempt are added: the baseline is what the whole file costs. Stems that have no
# line yet are added. Torn summary lines (fewer than 9 fields) are ignored. Run it on a CLEAN full run only; it does not check that.
# And only on a SERIAL one (gate.sh alone, not e2e/gate-shards.sh's merged summary.txt): sharded per-file seconds are inflated
# by the other shards' load and would skew gate-shards' LPT plans.
# BASELINE_FILE overrides the target (tests).
set -uo pipefail
export LC_ALL=C
[ $# -eq 1 ] && [ -f "$1" ] || { echo "usage: refresh-baseline.sh SUMMARY.txt" >&2; exit 2; }
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TARGET="${BASELINE_FILE:-${DIR}/baseline-durations.txt}"
[ -f "$TARGET" ] || : > "$TARGET"
TMP="$(mktemp "${TARGET}.XXXXXX")" || exit 1
trap 'rm -f "$TMP"' EXIT
awk '
  function fld(k,   i) { for (i = 1; i <= NF; i++) if (index($i, k "=") == 1) return substr($i, length(k) + 2) + 0; return 0 }
  function partial(   i) { for (i = 1; i <= NF; i++) if ($i == "retry=partial") return 1; return 0 }
  NR == FNR { if (NF >= 3 && $0 !~ /^[[:space:]]*#/) { old[$2] = $1 " " $3; seen[$2] = 1 } next }
  NF >= 9 && $3 ~ /^attempt=/ {
    s = $2; secs = fld("secs")
    if (partial()) acc[s] += secs; else acc[s] = secs   # seconds since the last whole-file attempt
    if ($1 == "ok" || $1 == "FLAKY_LOAD") { new[s] = acc[s]; cnt[s] = fld("passed") + fld("failed") + fld("ignored"); seen[s] = 1 }
  }
  END { for (s in seen) { if (s in new) printf "%.2f %s %d\n", new[s], s, cnt[s]; else print old[s] ? substr(old[s], 1, index(old[s], " ") - 1) " " s " " substr(old[s], index(old[s], " ") + 1) : "" } }
' "$TARGET" "$1" | grep -v '^$' | sort -k1,1nr -k2,2 > "$TMP" || exit 1
[ -s "$TMP" ] || { echo "refresh-baseline: nothing to write" >&2; exit 1; }
mv "$TMP" "$TARGET"; trap - EXIT
echo "refresh-baseline: $(wc -l < "$TARGET") stems, $(awk '{ t += $1 } END { printf "%d", t }' "$TARGET") s total -> ${TARGET}"

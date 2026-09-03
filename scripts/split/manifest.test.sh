#!/usr/bin/env bash
# Verifies scripts/split/manifest.tsv against the split-baseline tag.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
manifest=scripts/split/manifest.tsv
fail=0
# Files deliberately copied to more than one repo.
shared='^(tsconfig\.json|vitest\.config\.ts|\.prettierrc|\.gitignore|LICENSE|src/rag/|src/transcription/|src/runtime/embedding-client(\.test)?\.ts|src/capabilities/rag-config(\.test)?\.ts|src/capabilities/transcription-config(\.test)?\.ts|src/runtime/preprocessors/(rag|transcription)-preprocessor(\.test)?\.ts|src/metrics/rag(\.test)?\.ts|src/runtime/direct-llm-runner\.rag\.test\.ts|e2e/lib/http-test-channel\.ts)$'
while IFS=$'\t' read -r repo src dest; do
  [[ -z "$repo" || "$repo" == \#* ]] && continue
  if ! git cat-file -e "split-baseline:${src%/}" 2>/dev/null; then
    echo "MISSING at split-baseline: $src (repo $repo)"; fail=1
  fi
done < "$manifest"
# duplicate sources
dups=$(grep -v '^#' "$manifest" | cut -f2 | sort | uniq -d || true)
for d in $dups; do
  if ! [[ "$d" =~ $shared ]]; then echo "DUPLICATE source not in shared list: $d"; fail=1; fi
done
if [[ $fail -ne 0 ]]; then exit 1; fi
echo "manifest ok: $(grep -vc '^#' "$manifest") entries"

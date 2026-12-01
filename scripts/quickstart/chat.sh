#!/usr/bin/env bash
# scripts/quickstart/chat.sh - talk to the quick start as its single user `me` (docs/specs/2026-12-01-v2-selfhost-first-run.md Q7).
#
#   chat.sh "text"      send one message, print the reply, exit
#   chat.sh             an interactive loop: type a line, read the reply; an empty line is skipped, `exit`/`quit`/Ctrl-D ends
#
# It opens `kubectl port-forward svc/channel-http` bound to 127.0.0.1 on a free port for as long as it runs (killed on every exit
# path) and POSTs to reference/channel-http's `/message`: {user, conversation, text, idempotency_key}; the reply is an SSE stream
# whose last event is {"done":true,"text":...}. SECURITY: while it runs, any process of any user on this host can post as `me`
# through that port (the adapter has no caller authentication), so use it on a single-user host.
set -euo pipefail
# shellcheck source=lib.sh
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

case "${1:-}" in
  --help|-h) sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d' | sed 's/^# \{0,1\}//'; exit 0 ;;
esac
[ $# -le 1 ] || { echo "chat.sh: one message argument at most (quote it)" >&2; exit 2; }
qs_require kubectl curl python3

trap 'qs_pf_stop' EXIT
trap 'exit 130' INT TERM HUP

qs_port_forward channel-http 8081
BASE="http://127.0.0.1:$QS_PF_PORT"

# send_message TEXT: prints the reply text on stdout. Neither the text nor the JSON body is in any argv: the text reaches python on
# stdin (only the random idempotency key is an argument) and the body reaches curl on stdin.
send_message() {
  local text="$1" key body out rc=0 code
  key="$(qs_rand_hex 16)"
  body="$(printf '%s' "$text" | python3 -I -c 'import json,sys; print(json.dumps({"user":"me","conversation":"me","kind":"direct","text":sys.stdin.read(),"idempotency_key":sys.argv[1]}))' "$key")"
  # No --fail-with-body: the HTTP status is appended after the body (-w) so a non-2xx answer can be shown with its body.
  out="$(printf '%s' "$body" | curl -sS -N --max-time 300 -H 'content-type: application/json' -d @- -w '\n%{http_code}' "$BASE/message")" || rc=$?
  if [ "$rc" -ne 0 ]; then
    printf 'chat.sh: the adapter did not answer (curl exit %s): %s\n' "$rc" "$out" >&2
    return 1
  fi
  code="${out##*$'\n'}"
  out="${out%$'\n'*}"
  case "$code" in
    2??) ;;
    *) printf 'chat.sh: the adapter answered HTTP %s: %s\n' "$code" "$out" >&2; return 1 ;;
  esac
  # SSE: lines `data: {json}`; chunks are {"delta"}, the last is {"done":true,"text"}. Typing, activity and approval events are skipped.
  printf '%s\n' "$out" | python3 -I -c '
import json, sys
text = None
for line in sys.stdin:
    line = line.rstrip("\r\n")
    if not line.startswith("data:"):
        continue
    try:
        ev = json.loads(line[5:].strip())
    except ValueError:
        continue
    if isinstance(ev, dict) and ev.get("done"):
        text = ev.get("text", "")
if text is None:
    sys.stderr.write("chat.sh: the reply stream ended without a final message\n")
    sys.exit(1)
# reference/channel-http renders the End error of a failed turn into the final text as `Error { code: "...", message: "..." }`.
if text.startswith("Error { code:"):
    sys.stderr.write("chat.sh: the turn failed: " + text + "\n")
    sys.exit(1)
print(text)
'
}

if [ $# -eq 1 ]; then
  send_message "$1"
else
  echo "kubeclaw quick start chat (as 'me'). An empty line is skipped; exit, quit or Ctrl-D ends." >&2
  while IFS= read -r -p 'you> ' line; do
    case "$line" in ''|' ') continue ;; exit|quit) break ;; esac
    send_message "$line" || true
  done
  echo >&2
fi

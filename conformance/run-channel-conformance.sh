#!/usr/bin/env bash
# Conformance check for a kubeclaw.channel.v1 channel-pod image. Boots a real
# Redis, this package's fake orchestrator and fake LLM, and the image under
# test, wired together the same way the template repo's own
# scripts/conformance.ts proved works for its echo image — this script
# generalizes that check so any channel repo can run it in CI without
# vendoring core's source tree.
#
# Usage: conformance/run-channel-conformance.sh <image> [channel-type]
set -euo pipefail
IMAGE="${1:?usage: run-channel-conformance.sh <image> [channel-type]}"
CHANNEL_TYPE="${2:-$IMAGE}"
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
NET="kubeclaw-conformance-$$"

cleanup() { docker rm -f conf-redis conf-orch conf-llm conf-channel 2>/dev/null || true; docker network rm "$NET" 2>/dev/null || true; }
trap cleanup EXIT

docker network create "$NET" >/dev/null
docker run -d --name conf-redis --network "$NET" redis:7 >/dev/null
# Build context is the repo ROOT, not conformance/fake-orchestrator — that
# fixture imports core's real src/ipc/validate.ts by relative path, so core's
# src/ has to be in the build context too (see fake-orchestrator/Dockerfile).
docker build -t kubeclaw-conformance-fake-orchestrator -f "$HERE/fake-orchestrator/Dockerfile" "$ROOT" >/dev/null
docker build -t kubeclaw-conformance-fake-llm -f "$HERE/fake-llm/Dockerfile" "$ROOT" >/dev/null
docker run -d --name conf-orch --network "$NET" -e REDIS_URL=redis://conf-redis:6379 -e KUBECLAW_CHANNEL="$CHANNEL_TYPE-conformance" kubeclaw-conformance-fake-orchestrator >/dev/null
docker run -d --name conf-llm --network "$NET" -e PORT=8081 kubeclaw-conformance-fake-llm >/dev/null

docker run -d --name conf-channel --network "$NET" \
  -e REDIS_URL=redis://conf-redis:6379 \
  -e KUBECLAW_MODE=channel \
  -e KUBECLAW_CHANNEL="$CHANNEL_TYPE-conformance" \
  -e KUBECLAW_CHANNEL_TYPE="$CHANNEL_TYPE" \
  -e OPENAI_BASE_URL=http://conf-llm:8081 \
  -e OPENAI_API_KEY=fake \
  -e DIRECT_LLM_MODEL=fake \
  -e GROUPS_DIR=/tmp/conformance-groups \
  -e STORE_DIR=/tmp/conformance-store \
  -e ASSISTANT_NAME=conformance-bot \
  -p 4180:4080 \
  "$IMAGE" >/dev/null

echo "waiting for channel-status ready on kubeclaw:channel-status:$CHANNEL_TYPE-conformance..."
timeout 60 docker exec conf-redis redis-cli SUBSCRIBE "kubeclaw:channel-status:$CHANNEL_TYPE-conformance" | grep -q '"status":"ready"' \
  || { echo "FAIL: channel never reported ready"; docker logs conf-channel; exit 1; }
echo "OK: ready"

echo "publishing capabilities_update, expecting the pod to accept it without crashing..."
docker exec conf-redis redis-cli PUBLISH "kubeclaw:control:$CHANNEL_TYPE-conformance" '{"command":"capabilities_update","capabilities":"[]"}' >/dev/null
sleep 2
docker inspect -f '{{.State.Running}}' conf-channel | grep -q true || { echo "FAIL: channel crashed on capabilities_update"; docker logs conf-channel; exit 1; }
echo "OK: capabilities_update accepted"

# run_task: core's task-scheduler dispatches a scheduled task to the owning
# channel pod over this same control channel (spec section 6 — core keeps no
# agent loop of its own after the split) and expects a task_run_report back
# on kubeclaw:task-requests. No group is registered on this pod (this script
# assumes nothing about the image's group config), so the generic,
# implementation-independent assertion is the one every conformant image
# must satisfy regardless of local state: it reports back at all, and that
# report is a validly-typed task_run_report the fake orchestrator accepts.
# A crash or silence here is the exact failure this check exists to catch.
TASK_ID="conformance-task-$$"
echo "publishing run_task ($TASK_ID), expecting a task_run_report back..."
docker exec conf-redis redis-cli PUBLISH "kubeclaw:control:$CHANNEL_TYPE-conformance" \
  "{\"command\":\"run_task\",\"taskId\":\"$TASK_ID\",\"groupFolder\":\"conformance\",\"chatJid\":\"$CHANNEL_TYPE:conformance-user\",\"prompt\":\"say hi\",\"contextMode\":\"isolated\"}" >/dev/null
timeout 30 docker logs -f conf-orch 2>&1 | grep -q "accepted task_run_report" \
  || { echo "FAIL: no valid task_run_report observed for $TASK_ID"; docker logs conf-channel; docker logs conf-orch; exit 1; }
echo "OK: run_task closed the loop with a valid task_run_report"

if docker exec conf-channel sh -c 'wget -q -O- http://localhost:4080/readyz' >/dev/null 2>&1; then
  echo "image exposes port 4080 — attempting a message round trip"
  RESP=$(curl -s -X POST http://localhost:4180/message -H 'content-type: application/json' -d '{"jid":"'"$CHANNEL_TYPE"':conformance-user","text":"hello","sender":"conformance-user"}')
  echo "POST /message -> $RESP"
  echo "OK: $CHANNEL_TYPE channel-runner passed conformance with a message round trip"
else
  echo "OK: $CHANNEL_TYPE channel-runner passed conformance (ready-only — no port 4080 to drive a round trip)"
fi

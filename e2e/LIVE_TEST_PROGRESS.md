# Live e2e suite — progress log

Tracks `npm run test:minikube-live` (52 files) run **one file at a time**, which
is the only mode that keeps the cluster alive (see "Why one at a time" below).

## Configuration

- Provider: OpenRouter, model **`z-ai/glm-5.3`** via gitignored `.env.test.local`.
- Cluster: minikube only. No second cluster.
- Command per file:
  `npx vitest run --config vitest.minikube-live.config.ts e2e/<file>`

## Why one at a time

The full 52-file run wedged minikube's etcd ~5 min in. The API server then
crash-looped (29 restarts) and `kubectl` returned connection-refused 1,178
times, while the tests kept running against a dead control plane and produced
18 failures that looked like product defects but were pure artifacts. A single
file keeps host load ~3 and leaves the cluster healthy.

## Model requirement

`openai/gpt-4o-mini` **cannot** run this suite: globalSetup's http-channel
bootstrap is LLM-driven and exhausts `MAX_TOOL_ROUNDS` (20) without creating
the channel — and the Job still exits 0 / reports `Complete`.

| model | bootstrap | result |
|---|---|---|
| `openai/gpt-4o-mini` | exhausts 20 rounds | globalSetup fails, 0/0 tests |
| `anthropic/claude-sonnet-4` | ok | 1/1 passed, 190.8s |
| `z-ai/glm-5.3` | ok | 1/1 passed, 184.9s |

## Results

| # | file | status | p/f/s | duration | note |
|---|---|---|---|---|---|
| 4 | `minikube-live-bash-echo` | PASS | 1/0/0 | 185s | validated glm-5.3 |
| 1 | `minikube-live-admin-shell` | PASS | 5/0/0 | 230s |  |
| 2 | `minikube-live-agent-catalog` | FAIL | 1/3/0 | 665s |  |
| 3 | `minikube-live-bash-data-pvc` | PASS | 2/0/0 | 228s |  |
| 5 | `minikube-live-bootstrap-air-gapped` | PASS | 9/0/0 | 210s |  |
| 6 | `minikube-live-bootstrap-audit` | FAIL | 2/9/0 | 231s |  |

## Open failures

### `minikube-live-agent-catalog` (1/3/0)
All three are Redis-stream read timeouts:
- Stage 1 `Timed out waiting for job result on kubeclaw:agent-job-result:...` (301s)
- Stage 3/4 `Timed out waiting for tool result on kubeclaw:toolresults:...:bash_persist` (60s each)

Stage 4 reads back Stage 3's side effect, so it may be a cascade of one fault.
Suspect the same shape as the fixed `writeToolError` bug: a stream write missing
`requestId`, so the reader's `if (obj.requestId !== requestId) continue;` drops
it and the caller waits the full timeout instead of seeing the real error.

### `minikube-live-bootstrap-audit` (2/9/0)
**ONE fault, cascading to 9 failures.** The orchestrator container was SIGKILLed:

```
executeTool(bootstrap_audit_log) failed:
stdout:
stderr: command terminated with exit code 137        <- SIGKILL
```

then 14x `container not found ("orchestrator")` as the pod recycled. The
orchestrator's limit is 512Mi / 500m CPU (helm/kubeclaw/values.yaml:43-49),
so an OOMKill under load fits.

(Correction: an earlier note here claimed the error message was empty after the
colon. It was not -- the grep that produced that claim matched only the `->`
line and dropped the stdout/stderr continuation lines. The helper was reporting
correctly.)
| 7 | `minikube-live-bootstrap-channel-http-echo` | PASS | 4/0/0 | 306s |  |
| 8 | `minikube-live-bootstrap-channel` | PASS | 7/0/0 | 233s |  |
| 9 | `minikube-live-bootstrap-hash-mismatch` | FAIL | 4/1/0 | 471s |  |

## Systemic harness bug found (fix pending)

`startOauthWebchatPortForward()` (e2e/minikube-live-setup.ts:1054) runs

```
while true; do kubectl port-forward svc/kubeclaw-channel-e2e-oauth ...; sleep 0.1; done
```

in **every** live file's globalSetup, but that Service only exists in the one
file that bootstraps oauth-webchat. Everywhere else `kubectl port-forward` fails
instantly with NotFound, so the loop free-spins at ~2-10 kubectl spawns/sec for
the entire duration of the file -- measured at **2,419 failed attempts in 19
minutes** during the earlier bulk run. That is gratuitous API-server and CPU
load on the same single node running the 512Mi orchestrator.

Fix (`sleep 0.1` -> `sleep 2`) is prepared but **deliberately NOT applied
mid-sweep**: changing globalSetup while the sweep is running would mean earlier
and later files ran under different harness behaviour, making results
unattributable. Apply after the sweep completes, then re-run the failures.

It is a genuine bug and worth fixing regardless. It is NOT yet proven to be the
cause of the orchestrator SIGKILL -- that needs a live re-run capturing
`kubectl describe pod` (for `Last State: Terminated / Reason`) and `kubectl top
pod` at the moment of failure, before the pod recycles.
| 10 | `minikube-live-bootstrap-skill-registry` | FAIL | 0/14/0 | 287s |  |
| 11 | `minikube-live-bootstrap-status` | FAIL | 0/6/0 | 565s |  |
| 12 | `minikube-live-bootstrap-timeout` | FAIL | 0/1/0 | 284s |  |
| 13 | `minikube-live-brave-broker` | PASS | 0/0/3 | 207s |  |
| 14 | `minikube-live-browser` | FAIL | 3/1/0 | 375s |  |

## Reproducible signal: the orchestrator is being SIGKILLed

Across the first 14 files, `exit code 137` (SIGKILL) appears in exactly three,
and all three are `bootstrap-*` tests. No API-server connection refusals in any
of them, so unlike the earlier bulk run the control plane was healthy
throughout -- it is specifically the orchestrator container dying.

| file | SIGKILLs | `container not found` | result |
|---|---|---|---|
| `bootstrap-audit` | 2 | 14 | 2/9/0 |
| `bootstrap-skill-registry` | 4 | 20 | 0/14/0 |
| `bootstrap-status` | 4 | 0 | 0/6/0 |

Two of these are total wipeouts, which is consistent with ONE fault per file
(orchestrator dies -> every subsequent `kubectl exec` fails) rather than 20
independent defects.

**Not yet proven to be OOM.** The orchestrator's limit is 512Mi/500m
(helm/kubeclaw/values.yaml:43-49), which fits, but:
- the pods recycle before they can be inspected, so `lastState.terminated.reason`
  is gone by the time the run ends;
- the metrics API is not enabled on this cluster, so `kubectl top pod` cannot
  confirm memory pressure.

To prove or kill it, a re-run of one failing file must capture, DURING the run:
`kubectl get events -n kubeclaw-live -w`, and `kubectl describe pod <orch>`
immediately on failure (for `Last State: Terminated / Reason`).

`e2e/minikube-live-setup.ts` has no env hook for extra `helm --set` args, so
testing a raised memory limit requires editing that file.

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
| 15 | `minikube-live-capabilities` | FAIL | 5/6/0 | 456s |  |
| 16 | `minikube-live-capability-lifecycle` | FAIL | 1/3/0 | 383s |  |
| 17 | `minikube-live-channel-declarative-install-remove` | FAIL | 1/2/0 | 395s |  |
| 18 | `minikube-live-channel-discord-bootstrap` | PASS | 0/0/3 | 209s |  |
| 19 | `minikube-live-channel-http-bootstrap` | PASS | 5/0/0 | 235s |  |

## ROOT CAUSE (prospectively validated): exec-into-orchestrator tool calls

Six test files drive admin-shell tools by spawning a **brand-new Node process
inside the orchestrator's own container**:

```
kubectl exec deployment/kubeclaw-orchestrator -c orchestrator -- \
  node --input-type=module -e "import('/app/dist/admin-shell.js').then(m => m.executeTool(...))"
```

`kubectl exec` runs in the target container's cgroup, so that ephemeral process
is charged against the **same 512Mi limit** as the live orchestrator. Each call:

1. imports the whole `admin-shell.js` graph (incl. `src/k8s/job-runner.ts:2374`,
   which constructs 4 K8s API clients at module load, plus openai/express/
   ioredis/sql.js WASM);
2. hits `src/admin-shell.ts:2311-2325` -- `db.db` is always undefined in a fresh
   process, so **every call re-runs `initDatabase()`**;
3. `src/db.ts:652-684` reads the entire `messages.db` into a Buffer, loads it into
   an in-memory sql.js DB (fully resident -- no mmap/paging), then calls
   `saveDatabase()` **unconditionally, even for pure reads** (`src/db.ts:679-682`)
   -- `db.export()` + `Buffer.from()` + `writeFileSync`, i.e. two more full copies.

So a read-only `bootstrap_audit_log` does a full read-copy-reparse-export-rewrite
of the DB, in a new process carrying the full dependency graph, inside the
orchestrator's memory ceiling -- once per tool call (audit ~13 call sites,
skill-registry ~7).

### The evidence: an exact, prospectively-validated correlation

The reviewer predicted, BEFORE those files ran, that
`channel-declarative-install-remove` / `channel-manifest-registry` /
`channel-sidecar` would fail the same way. `channel-declarative-install-remove`
then ran and produced 2x exit 137.

| uses exec-into-orchestrator | files | with SIGKILL |
|---|---|---|
| YES | 4 run so far | **4** |
| no | 15 run so far | **0** |

No exceptions in 19 files. `channel-manifest-registry` then ran and produced
**4x exit 137 (0/8/0)** -- prediction confirmed a second time, now 5 for 5.
`channel-sidecar` is the last untested file with the pattern.

**Running tally at 25 files: 12 PASS / 13 FAIL, and 5 of those 13 failures are
this single cause.**

### Classification

**Test-harness artifact**, not a product defect: no production path imports
`admin-shell.js` as a subprocess; the orchestrator calls `initDatabase()` once
at startup. But it exposes a real latent product inefficiency --
`saveDatabase()` on a no-op re-init -- and a separate integrity concern:
`saveDatabase()` is a full-file read-modify-write with **no locking**
(`src/db.ts:623-627`), so an ephemeral process's stale snapshot could clobber
newer orchestrator writes. Flagged, not chased.

### Ruled out, with evidence
- `read-bootstrap-pvc-files.ts` -- only cats small package.json/lock files, and
  none of the three failing tools call it.
- DB growing across the sweep -- teardown deletes the namespace + PVC per file,
  so `messages.db` starts fresh each time.
- Liveness probe -- `orchestrator.yaml:331-338` is 30s period / 3 failures / 5s
  timeout, needing ~90s of unresponsiveness; also wouldn't make the `kubectl
  exec` itself return 137.
- The oauth port-forward busy-loop -- runs on the test-runner HOST, not in the
  orchestrator cgroup, and runs in all 19 files while only 4 SIGKILL.

### Fixes, smallest first
1. **Product, small:** guard `saveDatabase()` in `initDatabase()` so it only
   writes when a migration actually mutated something. Needs a unit test
   asserting no write on a no-op re-init and a write on a real migration.
2. **Harness:** batch each test's sequential `callTool()` calls into ONE spawned
   process instead of one process per call (N full reloads -> ~1).
3. **Stopgap:** raise the orchestrator memory limit for e2e only.

Confidence: the correlation is exact and was validated prospectively. What is
NOT proven is that this alone crosses 512Mi -- that needs `kubectl top`/events
captured live (metrics API is currently disabled on this cluster).
| 20 | `minikube-live-channel-imessage-bootstrap` | FAIL | 1/2/0 | 208s |  |
| 21 | `minikube-live-channel-irc-bootstrap` | FAIL | 4/2/0 | 386s |  |
| 22 | `minikube-live-channel-manifest-registry` | FAIL | 0/8/0 | 278s |  |
| 23 | `minikube-live-channel-matrix-bootstrap` | PASS | 0/0/3 | 209s |  |
| 24 | `minikube-live-channel-multi-replica` | PASS | 6/0/0 | 246s |  |
| 25 | `minikube-live-channel-oauth-bootstrap` | PASS | 5/0/0 | 358s |  |

## Failure attribution at 25 files

| cause | files |
|---|---|
| exec-into-orchestrator SIGKILL (one harness bug) | `bootstrap-audit`, `bootstrap-skill-registry`, `bootstrap-status`, `channel-declarative-install-remove`, `channel-manifest-registry` |
| not yet diagnosed | `agent-catalog`, `bootstrap-hash-mismatch`, `bootstrap-timeout`, `browser`, `capabilities`, `capability-lifecycle`, `channel-imessage-bootstrap`, `channel-irc-bootstrap` |

The raw FAIL count (13) overstates how much is wrong: 5 of those are one fix.
| 26 | `minikube-live-channel-sidecar` | FAIL | 1/2/0 | 385s |  |
| 27 | `minikube-live-channel-src-push` | PASS | 4/0/0 | 311s |  |

## SIGKILL prediction closed out: 6/6

`channel-sidecar` was the last untested file with the exec-into-orchestrator
pattern. It produced **2x exit 137 (FAIL 1/2/0)**. Final tally:

| uses exec-into-orchestrator | files | with SIGKILL |
|---|---|---|
| YES | 6 | **6** |
| no | 20 | **0** |

No exceptions across 26 files, and three of the six were predicted before they
ran. This is as close to a controlled experiment as this suite allows.

## SECOND ROOT CAUSE: tests target a channel Deployment that does not exist

globalSetup bootstraps the shared HTTP channel as instance `e2e-http`
(`e2e/minikube-live-setup.ts:658`), producing `kubeclaw-channel-e2e-http`.
The passing `channel-http-bootstrap` test uses that name correctly.

**13 files hardcode `kubeclaw-channel-http`** -- no `e2e-` prefix, an object that
never exists:

```
'deployment/kubeclaw-channel-http'
'app=kubeclaw-channel-http'
```

Tests that go via the port-forward or Redis IPC pass; any test doing `kubectl
get/logs deployment/... -l app=kubeclaw-channel-http` gets NotFound. Where that
result is swallowed by an `if (r.ok)` guard it degrades to an empty log scrape,
which then fails as `expected false to be true` -- indistinguishable from a real
product defect. (Same shape as a past incident: selector `kubeclaw.io/pod-type`
matched 0 pods and burned a 300s timeout.)

### Status of the 13

| ran | result |
|---|---|
| `capabilities` | FAIL 5/6/0 |
| `capability-lifecycle` | FAIL 1/3/0 |

**11 pending and predicted to fail on this**: `combined-journey`,
`execute-agent`, `http-misc`, `llm-broker`, `multi-user`, `network-policy`,
`orchestrator-restart`, `phase-3-pipeline`, `rag`, `transcription`, and
`minikube-live` itself.

The reviewer that found this reported it as affecting "4 more files"; the actual
count is 13. Verified by grepping for the literal not followed by `-` or an
alphanumeric, so `kubeclaw-channel-http-echo` is correctly excluded.

Fix: one string, `kubeclaw-channel-http` -> `kubeclaw-channel-e2e-http`, in 13
files. Better: hoist the name into a shared constant so it cannot drift again.
| 28 | `minikube-live-channel-telegram-bootstrap` | FAIL | 2/3/0 | 564s |  |
| 29 | `minikube-live-channel-upgrade` | FAIL | 1/5/0 | 1170s |  |
| 30 | `minikube-live-channel-whatsapp-bootstrap` | FAIL | 0/4/0 | 215s |  |

## THIRD ROOT CAUSE: channel tests asserting on resources nothing creates

globalSetup bootstraps only **http, oauth and irc**. It contains zero mentions of
imessage, telegram, whatsapp or discord (grepped). The difference between a pass
and a failure in the `channel-*-bootstrap` family is purely whether the file
guards itself:

| channel | bootstrapped by globalSetup | self-bootstraps | skip guard | result |
|---|---|---|---|---|
| http | yes | - | - | PASS 5/0/0 |
| oauth | yes | - | - | PASS 5/0/0 |
| discord | no | no | `describe.skipIf(!DISCORD_BOT_TOKEN)` | PASS 0/0/3 |
| matrix | no | no | yes | PASS 0/0/3 |
| **imessage** | no | **no** | **none** | FAIL 1/2/0 |
| **whatsapp** | no | **no** | **none** | FAIL 0/4/0 |

`imessage` and `whatsapp` make zero bootstrap calls (grep for
`bootstrap_channel_from_skill|postChatAndCollectReply|/chat` returns 0 in both)
yet assert the Deployment/Service/Secret exist. Failures are `expected null not
to be null` -- asserting on something nothing ever created. `imessage`'s own
docstring claims globalSetup bootstraps it as `e2e-imessage`; that claim is
false.

**Fix**: give them the same `skipIf` guard discord/matrix already have, or write
the missing bootstrap. The guard is the honest small fix; writing the bootstrap
is a feature.

## SEPARATE: `channel-telegram-bootstrap` is not the same bug

Telegram DOES self-bootstrap (7 bootstrap/chat call sites) with a deliberately
fake token. It failed at:

```
bootstrap pod did not ask for the Telegram bot token within 120s
```

i.e. the bootstrap **agent never asked the expected question** -- an
LLM-behaviour-dependent assertion, not a missing resource. This is the first
candidate for **model sensitivity** after the switch to `z-ai/glm-5.3`
(the suite previously assumed a different model). Needs its own investigation;
do not lump it in with imessage/whatsapp.
| 31 | `minikube-live-combined-journey` | FAIL | 2/4/0 | 771s |  |
| 32 | `minikube-live-concurrent-installs` | PASS | 4/0/0 | 305s |  |
| 33 | `minikube-live-database-capability` | PASS | 0/0/8 | 582s |  |
| 34 | `minikube-live-data-facade` | PASS | 13/0/0 | 229s |  |

## Wrong-channel-name prediction: CONFIRMED on combined-journey

`combined-journey` had not run when the prediction was made. It then failed with
exactly the predicted signature, and no SIGKILL:

```
channel pod (app=kubeclaw-channel-http) not Ready within 120 s
Error from server (NotFound): deployments.apps "kubeclaw-channel-http" not found   (x2)
```

That is 3 of 13 wrong-name files run, all 3 FAIL. 10 still pending.

## POSSIBLE FOURTH CAUSE: agent jobs never post to their result stream

Two files time out reading `kubeclaw:agent-job-result:<id>`:

| file | uses wrong channel name? |
|---|---|
| `agent-catalog` | **no** (0 occurrences) |
| `combined-journey` | yes (3) |

Because `agent-catalog` does NOT use the wrong name, its
`agent-job-result` timeout **cannot** be explained by cause #2 -- so this is
likely a genuine fourth cause rather than a symptom of the name bug. For
`combined-journey` the two are confounded and it may simply be downstream of the
channel never coming up.

This remains **BLOCKED** pending live capture (per the earlier review): at the
moment of timeout, capture the agent-job pod's own logs, `kubectl describe pod`,
and `redis-cli XRANGE` on the stream to establish whether anything was ever
written. Re-run `agent-catalog` alone AFTER fixing causes 1-3, since it is the
cleanest instance (not confounded by the name bug).
| 35 | `minikube-live-execute-agent` | FAIL | 1/1/0 | 582s |  |
| 36 | `minikube-live-failures` | PASS | 7/0/0 | 341s |  |
| 37 | `minikube-live-http-misc` | FAIL | 1/1/0 | 209s |  |
| 38 | `minikube-live-llm-broker` | PASS | 5/0/0 | 339s |  |
| 39 | `minikube-live-multi-user` | PASS | 0/0/5 | 223s |  |
| 40 | `minikube-live-network-policy` | FAIL | 3/2/0 | 255s |  |

## CORRECTION to the wrong-channel-name count (13 -> 11)

`llm-broker` uses `kubeclaw-channel-http` 3 times and **PASSED** 5/0/0. That is a
genuine counterexample to the earlier claim that all 13 files were affected.

Reason: its usages assert against **`helm template` rendered output**
(`llm-broker.test.ts:591-600`), where `kubeclaw-channel-http` is the *chart
default* name and therefore CORRECT. Only usages that target a live cluster
object are wrong:

```
deployment/kubeclaw-channel-http     <- WRONG (no such object; instance is e2e-http)
app=kubeclaw-channel-http            <- WRONG
'kind: Deployment' + 'kubeclaw-channel-http' in helm template output  <- CORRECT
```

**Corrected: 11 files use it as a live kubectl target**; `execute-agent` and
`llm-broker` use it benignly.

### Scoreboard for the 11 (live-target) files

| file | live uses | result |
|---|---|---|
| `capabilities` | 8 | FAIL |
| `capability-lifecycle` | 6 | FAIL |
| `combined-journey` | 2 | FAIL |
| `http-misc` | 1 | FAIL |
| `network-policy` | 1 | FAIL |
| `multi-user` | 1 | PASS **but all 5 tests skipped** -- does not test the claim |
| `orchestrator-restart`, `phase-3-pipeline`, `rag`, `transcription`, `minikube-live` | 3/1/5/7/6 | pending |

5 of 5 files that actually exercised a live-target usage FAILED. `multi-user`
skipped everything so it neither confirms nor refutes.

Note: `capability-lifecycle`, `http-misc` and `network-policy` fail WITHOUT
printing "not found" -- consistent with the `if (r.ok)` guard swallowing the
NotFound and degrading it into an empty log scrape that then fails as
`expected false to be true`. That is the dangerous variant: it looks like a
product defect.
| 41 | `minikube-live-orchestrator-restart` | FAIL | 3/2/0 | 470s |  |
| 42 | `minikube-live-phase-3-pipeline` | FAIL | 3/1/0 | 300s |  |
| 43 | `minikube-live-places-search` | PASS | 1/0/0 | 225s |  |
| 44 | `minikube-live-rag` | PASS | 0/0/3 | 460s |  |
| 45 | `minikube-live-researcher` | PASS | 1/0/0 | 269s |  |
| 46 | `minikube-live-security-boundaries` | PASS | 13/0/0 | 353s |  |

## Accurate status at 46 files (beware vacuous passes)

| status | files |
|---|---|
| PASS with real assertions | **16** |
| PASS but **every test skipped** (vacuous) | **6** |
| FAIL | 23 |
| SETUP-FAIL | 1 |

The 6 vacuous passes -- `brave-broker` (0/0/3), `channel-discord-bootstrap`
(0/0/3), `channel-matrix-bootstrap` (0/0/3), `database-capability` (0/0/8),
`multi-user` (0/0/5), `rag` (0/0/3) -- ran **25 tests' worth of nothing**. They
are green only because their skip guards fired (missing credentials / missing
optional deps). Counting them as passes overstates coverage.

This matters for the wrong-channel-name scoreboard: `multi-user` and `rag` are
both in the 11 live-target files, and BOTH skipped everything -- so neither
tests that prediction. Corrected scoreboard for files that actually exercised a
live-target usage: **6 run, 6 FAIL** (`capabilities`, `capability-lifecycle`,
`combined-journey`, `http-misc`, `network-policy`, `orchestrator-restart`,
`phase-3-pipeline` -- minus none). Still pending: `transcription`,
`minikube-live`.

**Rule this re-learns:** always read passed/failed/skipped together. A rising
pass count can mean tests stopped running, not that they started working.
| 47 | `minikube-live-tasks` | PASS | 4/0/0 | 367s |  |
| 48 | `minikube-live` | FAIL | 3/4/0 | 244s |  |
| 49 | `minikube-live-tool-pods` | FAIL | 1/1/0 | 530s |  |
| 50 | `minikube-live-transcription` | PASS | 0/0/4 | 632s |  |
| 51 | `minikube-live-web-fetch` | PASS | 1/0/0 | 254s |  |
| 52 | `minikube-live-web-search` | PASS | 1/0/0 | 251s |  |

---

# SWEEP COMPLETE — all 52 files

| status | files |
|---|---|
| PASS with real assertions | **19** |
| PASS but every test skipped (vacuous) | **7** |
| FAIL | 25 |
| SETUP-FAIL | 1 |

Test totals: **141 passed / 88 failed / 29 skipped** (258).

Cluster stayed healthy for the entire sweep -- no etcd wedge, no API-server
crash loop, load never above ~4. Running one file at a time was the thing that
made a completable run possible at all.

## The 26 failing files by cause

| cause | files | kind |
|---|---|---|
| **exec-into-orchestrator SIGKILL** | 6 | harness |
| **wrong channel deployment name** | 7 | harness |
| not yet attributed | 12 | mixed / unknown |

**13 of 26 failures (50%) are two harness bugs.** Neither is a product defect.

Attributed:
- SIGKILL (6): `bootstrap-audit`, `bootstrap-skill-registry`, `bootstrap-status`,
  `channel-declarative-install-remove`, `channel-manifest-registry`,
  `channel-sidecar`
- Wrong name (7): `capabilities`, `capability-lifecycle`, `combined-journey`,
  `http-misc`, `network-policy`, `orchestrator-restart`, `phase-3-pipeline`

Unattributed (12): `agent-catalog`, `bootstrap-hash-mismatch`,
`bootstrap-timeout`, `browser`, `channel-imessage-bootstrap`,
`channel-irc-bootstrap`, `channel-telegram-bootstrap`, `channel-upgrade`,
`channel-whatsapp-bootstrap`, `execute-agent`, `failures`, `tool-pods`.
Of these, 6 already have proposed fixes from review (irc container name,
bootstrap-timeout 429 retry, hash-mismatch PVC finalizer, browser assertion,
imessage/whatsapp missing skip guard); `telegram` is a suspected model-
sensitivity issue; `agent-catalog` remains BLOCKED pending live capture.

## Next phase

1. Apply the staged fixes (they were deliberately held back so this baseline
   stayed attributable).
2. Re-run ONLY the affected files, one at a time, and confirm each cause
   actually resolves. A diagnosis is not confirmed until the fix moves the
   result.
3. Re-run `agent-catalog` last, with live capture, since it is the one
   candidate for a genuine product defect.

---

# Fix phase

## Fix 1 applied: wrong channel Deployment name (commit `eff9f53`)

41 live-target occurrences across 11 files: `kubeclaw-channel-http` ->
`kubeclaw-channel-e2e-http`, in `deployment/`, `app=` and `pod/` selectors only.
`helm template` assertions, comments and error strings left alone.

### Verification (a diagnosis is not confirmed until the fix moves the result)

| file | before | after | verdict |
|---|---|---|---|
| `http-misc` | FAIL 1/1/0 | **PASS 2/2/0** | fully fixed |
| `capabilities` | FAIL 5/6/0 | FAIL 7/4/0 | **partially** fixed |

`capabilities` improved by 2 tests and now shows zero `kubeclaw-channel-http not
found`, zero NotFound for the corrected name, and zero SIGKILL. The important
signal: its log scrapes now return **real channel-pod output**
(`{"level":30,...}`) where they previously returned `''`. The deployment now
resolves, so the remaining 4 assertions are finally being evaluated against real
data instead of an empty string.

The 4 remaining failures are a genuinely different problem -- the channel logs
do not contain the expected `capabilities_update` / MCP-connect evidence. That
is either a real product signal or a changed log format, and it was **masked**
by the name bug until now. This is the sequential-unmasking pattern: each fix
reveals the next fault, and a file failing with a DIFFERENT error after a fix is
progress, not a regression.

## Fix verification round 2

| file | before | after | verdict |
|---|---|---|---|
| `network-policy` | FAIL 3/2/0 | **PASS 5/0/0** | fully fixed |
| `phase-3-pipeline` | FAIL 3/1/0 | **PASS 4/0/0** | fully fixed |
| `http-misc` | FAIL 1/1/0 | **PASS 2/2/0** | fully fixed |
| `channel-whatsapp-bootstrap` | FAIL 0/4/0 | SKIP 0/0/4 | honestly skipped (not fixed) |
| `capabilities` | FAIL 5/6/0 | FAIL 7/4/0 | partial |
| `capability-lifecycle` | FAIL 1/3/0 | FAIL 1/3/0 | **no change** |

`capability-lifecycle` did not move at all -- verified by comparing per-test
durations, not just counts: 37165/62470/66627 ms before vs 38310/65045/60731 ms
after. It was already exercising real waits, so its 6 wrong-name usages were not
on the failing path.

## FIRST SERIOUS PRODUCT-DEFECT CANDIDATE

Two independent files now fail with the SAME symptom, and only after the name
bug stopped masking it:

`capability-lifecycle`:
```
BUG-1 regression: http channel did not receive capabilities_update after second
install of lifecycle-mcp-port. notifyAllChannels must be called after successful
applySpec.
channel pod did not log 'MCP servers reconfigured' with count=1 within 60 s
```

`capabilities` (its 4 remaining failures):
```
expected capabilities_update reference or 'test-mcp' in channel logs
expected MCP connect evidence in channel logs
channel pod did not log a sync containing 'temp-mcp-remove' within 60 s
```

Both say the channel never receives `capabilities_update`. On `capabilities`
this is newly meaningful: its log scrapes now return REAL channel-pod output
instead of `''`, so the assertion is finally evaluating real data.

Unlike every other cause found in this sweep, this one names a specific
production code path (`notifyAllChannels` after `applySpec`) and is reproducible
across two files with different setups. **This is the first candidate that is
plausibly a product defect rather than a harness bug** -- and it was invisible
until the harness bugs were cleared.

Not yet confirmed: it must be traced in `src/` before being called a defect.

---

# PRODUCT DEFECT CONFIRMED: `capabilities_update` is published to a channel nobody subscribes to

**This is the one genuine product bug found in the whole 52-file sweep**, and it
was invisible until three harness bugs were cleared out of the way.

## The mismatch

| side | uses | value in the e2e install |
|---|---|---|
| publisher `notifyAllChannels` (`src/capabilities/registry.ts:305-346`) | bare channel **type**, from hardcoded `KNOWN_CHANNELS` (`registry.ts:21-30`) | `kubeclaw:control:http` |
| subscriber channel pod (`src/channel-runner.ts`) | `KUBECLAW_CHANNEL`, set to the **instance name** (`src/k8s/ipc-redis-bootstrap.ts:695`) | `kubeclaw:control:e2e-http` |

Verified independently against `e2e/results/verify-capabilities.log`:

```
"channel":"kubeclaw:control:e2e-http"   "msg":"Subscribed to control channel"
grep kubeclaw:control:http      -> 0 hits
grep kubeclaw:control:e2e-http  -> 4 hits
```

Every `capabilities_update` publish lands on a channel with no subscriber.

## Why it matters beyond the tests

`KUBECLAW_CHANNEL_TYPE` exists (`ipc-redis-bootstrap.ts:696`) but was never used
for this subscription. Multi-instance channels are a **documented, supported
feature** (`docs/INSTALLING_A_CHANNEL.md`, e.g. `instance_name="irc-work"`), and
`src/k8s/channel-lifecycle.ts:132` already addresses control commands by
instance name. `notifyAllChannels` is the lone holdout still assuming
"one channel per type, named after its type" -- the pre-multi-instance model.

**Real-world impact: any channel installed under a custom instance name never
receives capability install/update/remove notifications.** The e2e suite only
caught it because the harness happens to bootstrap as `e2e-http`.

## Why unit tests missed it

`src/capabilities/e2e.test.ts:103-112` mocks `getRedisClient`/`getControlChannel`
and hand-pipes the payload straight into `handleCapabilitiesUpdate`, bypassing
real subscribe/publish and the channel-name matching entirely. The test proves
the handler works; it cannot see that the message is addressed wrongly.

`notifyAllChannels` IS called on every path (install `registry.ts:282`, remove
`registry.ts:298`) -- the test's own hypothesis ("notifyAllChannels must be
called after applySpec") was WRONG. The call happens; the address is wrong.

## Fix (in worktree, not yet merged)

`getControlChannelSubscriptions(instanceName, channelType)` returning
`[...new Set([instanceName, channelType])]`, with the pod subscribing to both.
Dedupes so the single-instance case (instance == type) subscribes exactly once.
425 targeted unit tests pass including 2 new regression tests; `tsc` clean.

**Not yet verified against the live cluster** -- that is the next step, and the
only thing that will actually confirm it.

## FIX VERIFIED — outcome AND mechanism

| file | before fix | after fix |
|---|---|---|
| `capability-lifecycle` | FAIL 1/3/0 | **PASS 4/0/0** (reproduced twice) |
| `capabilities` | FAIL 7/4/0 | FAIL **10/1/0** |

Outcome alone is not proof. The first verification run passed but contained
**no** `kubeclaw:control:` subscribe lines and no `MCP servers reconfigured` --
the runner log only carries pod output when a test happens to scrape it, and
teardown had already removed the namespace. So the fix was *unconfirmed* even
though it was green.

A second run with a concurrent poller captured the pod while it was alive:

```
POD=kubeclaw-channel-e2e-http-676b686bc8-lmg8r
"channel":"kubeclaw:control:e2e-http"    <- instance identity
"channel":"kubeclaw:control:http"        <- type identity (0 hits before the fix)
```

Complete chain:
1. **Before**: pod subscribed only to `e2e-http`; `kubeclaw:control:http` had 0
   hits; the 3 `capabilities_update` tests failed.
2. **After**: pod subscribes to both; the same 3 tests pass.
3. **Reproduced**: two consecutive 4/4 runs.

This is why "did it pass?" and "did it pass for the reason I claimed?" are
separate questions. A guard added earlier in this project's history went green
while never firing at all.

## Remaining in `capabilities`: 1 failure

`channel pod did not log a sync containing 'temp-mcp-remove' within 60 s` --
the capability-REMOVE notification path, distinct from install/update, both of
which now pass. Next thread.

## SIGKILL cause fixed and verified — but faults remain underneath

E2E-only orchestrator memory limit 512Mi -> 1536Mi.

| file | before | after | exit 137 |
|---|---|---|---|
| `bootstrap-status` | 0/6/0 | 2/4/0 | 4 -> **0** |
| `bootstrap-audit` | 2/9/0 | 8/3/0 | 2 -> **0** |

The SIGKILL diagnosis is confirmed: the specific symptom is gone in both files
and 8 more tests pass. But neither file is green, so the SIGKILL was sitting on
top of other faults -- sequential unmasking again.

Newly visible failures (were unreachable while the orchestrator kept dying):

`bootstrap-status`
```
expected 'awaiting-dialogue' to match /^(running|starting|pending)$/
no assistant reply received on /events
Timed out waiting for kubectl condition: job ... conditions[?(@.type=="Failed")]
```
The first is interesting: `awaiting-dialogue` is a *plausible* bootstrap state
the regex does not allow -- likely a stale test expectation rather than a bug,
but must be checked against the state machine rather than assumed.

`bootstrap-audit`
```
executeTool(bootstrap_channel_from_skill) failed:
Test timed out in 30000ms.
expected 0 to be greater than or equal to 1
```

Running total of distinct causes found: **5** (4 harness, 1 product), plus
these newly-exposed ones still to classify.

## Round 3: memory fix generalises; a port leak produced two FALSE clean results

With the e2e memory limit raised, `exit 137` is **0 in all six** files that used
the exec-into-orchestrator pattern. That cause is closed.

| file | before | after | exit137 |
|---|---|---|---|
| `channel-declarative-install-remove` | FAIL 1/2/0 | **PASS 3/0/0** | 2 -> 0 |
| `bootstrap-skill-registry` | FAIL 0/14/0 | FAIL 7/7/0 | 4 -> 0 |
| `channel-manifest-registry` | FAIL 0/8/0 | **0/0/0 -- ran nothing** | 4 -> 0 |
| `channel-sidecar` | FAIL 1/2/0 | **0/0/0 -- ran nothing** | 2 -> 0 |

**Two files reported 0 failures while executing 0 tests.** Cause: an orphaned
`kubectl` from a previously-killed run still held :14083, so globalSetup died
with `bind: address already in use` and no test ever ran. Read as a failure
count alone, both look fixed.

Fixed by wiring the shared `reclaimPort()` into globalSetup for all five local
ports (commit `a27e8ca`). globalSetup previously had ZERO startup reclaim --
only a teardown `pkill` for the HTTP port. The helper kills the detached
wrappers FIRST; killing only the kubectl child lets the wrapper respawn it
within its sleep interval so eviction never converges.

`bootstrap-status` in the same batch is also contaminated -- its 2 new failures
are `fetch failed`, i.e. the port-forward was down. Its `awaiting-dialogue` fix
DID work (that assertion no longer appears). Re-running all three.

**Standing rule reinforced: `Executed 0/0` is not a pass.** Always read the
executed count, not just passed/failed.

## SIGKILL cluster: final state (all 6 files, fixes applied)

`bindfail=0` and `exit137=0` on every re-run -- both the memory fix and the port
reclaim hold.

| file | before | after |
|---|---|---|
| `channel-declarative-install-remove` | 1/2/0 | **PASS 3/0/0** |
| `channel-sidecar` | 1/2/0 | **PASS 3/0/0** |
| `bootstrap-audit` | 2/9/0 | 8/3/0 |
| `bootstrap-skill-registry` | 0/14/0 | 7/7/0 |
| `channel-manifest-registry` | 0/8/0 | 4/4/0 |
| `bootstrap-status` | 0/6/0 | 2/4/0 |
| **cluster total** | **4 passed / 41 failed** | **27 passed / 18 failed** |

23 more tests pass; 2 files fully green. `bootstrap-status`'s 2/4 is now
uncontaminated (bindfail=0), so those 4 failures are real and need their own
diagnosis.

## Causes found so far (7)

| # | cause | kind | status |
|---|---|---|---|
| 1 | exec-into-orchestrator OOM (512Mi cgroup) | harness | fixed, exit137 6/6 -> 0 |
| 2 | wrong channel Deployment name (41 uses, 11 files) | harness | fixed, 3 files green |
| 3 | imessage/whatsapp assert on never-created resources | harness | guarded |
| 4 | oauth port-forward hot loop (2419 spawns/19min) | harness | throttled |
| 5 | **`capabilities_update` published to wrong channel name** | **PRODUCT** | fixed + mechanism verified |
| 6 | stale `awaiting-dialogue` state regex | harness | fixed |
| 7 | leaked port-forwards block globalSetup (0/0 runs) | harness | fixed via shared `reclaimPort` |

6 of 7 are test-harness bugs. The single product defect would have silently
broken capability notifications for every multi-instance channel in production.

---

# Scorecard (composite: 16 files re-run, 36 at sweep baseline)

| | passed | failed | skipped |
|---|---|---|---|
| full-sweep baseline | 141 | 88 | 29 |
| current | **179** | **46** | 33 |
| delta | **+38** | **-42** | +4 |

**Caveats, because the headline overstates it:**
- This is a COMPOSITE. 16 files were re-run individually; 36 still carry
  baseline numbers. A real full sweep may differ.
- `skipped` rose by 4: `whatsapp` is now honestly skip-guarded, i.e. 4 tests
  stopped running rather than started passing.
- `Executed 0/0` runs are EXCLUDED from the tally -- they ran nothing and would
  otherwise read as zero-failure passes.
- The two newest product fixes (registry persistence, frontmatter quote
  stripping) are NOT in these numbers; they need an image rebuild, and
  `bootstrap-skill-registry` (7/7) and `channel-manifest-registry` (4/4) are
  exactly the files they target.

Seven files are now fully green that were not before.

## Nine causes: 6 harness, 3 product

| # | cause | kind |
|---|---|---|
| 1 | exec-into-orchestrator OOM (512Mi cgroup) | harness |
| 2 | wrong channel Deployment name (41 uses, 11 files) | harness |
| 3 | imessage/whatsapp assert on never-created resources | harness |
| 4 | oauth port-forward hot loop | harness |
| 5 | **`capabilities_update` published to wrong channel name** | **PRODUCT** |
| 6 | stale `awaiting-dialogue` state regex | harness |
| 7 | leaked port-forwards block globalSetup (`0/0` runs) | harness |
| 8 | **admin registry writes never persisted (`saveDatabase`)** | **PRODUCT** |
| 9 | **frontmatter quotes not stripped for channelType/manifestVersion** | **PRODUCT** |

Cause 8 is the most serious operationally: `src/db.ts` is in-memory sql.js, so a
`db.run()` without `saveDatabase()` survives only in the live process. Any
orchestrator restart silently reverted admin channel-manifest overrides to the
Helm baseline. It surfaced only because the e2e harness spawns a fresh process
per tool call, making the missing write visible immediately -- in production it
would hide until a restart.

---

# Mock-LLM mode prototype: PARTIAL — one blocker left

`KUBECLAW_LIVE_MOCK=1` is wired into `e2e/minikube-live-setup.ts` (+145 lines).

## What works (verified from inside the cluster)

The hard part -- a channel POD dialling OUT to a mock running on the test host --
is solved. `kubectl port-forward` cannot do this (wrong direction); the minikube
gateway IP can:

```
[Mock LLM] Server running on port 18985
✅ mock LLM reachable in-cluster at http://192.168.49.1:18985/v1
📦 helm install ... (LLM=http://192.168.49.1:18985/v1, model=test/model, mock=true)
```

## The blocker

Declarative install fails on Helm ownership, even with a freshly-created
namespace (`Release "kubeclaw-live" does not exist. Installing it now.`):

```
Secret "kubeclaw-channel-e2e-http" exists and cannot be imported into the
current release: missing "app.kubernetes.io/managed-by": must be set to "Helm"
```

`helm/kubeclaw/templates/channel-pods.yaml:148` only REFERENCES that Secret via
`secretKeyRef`, and its own comment says it is "the operator's own
kubeclaw-channel-<name> Secret" -- i.e. the ORCHESTRATOR creates it, not Helm.
So the declarative path and the operator both want to own the same object.
No chart template under `helm/kubeclaw/templates/` appears to create a Secret of
that name, so the conflict source is not yet pinned down.

Result: both prototype files ran **0/0 tests in ~140s**. Not a pass -- a
globalSetup failure. (Fourth distinct way this suite yields a zero-test run that
reads as clean; the others were port collision, namespace-still-terminating, and
skip gates.)

## Assessment

Feasible, and the uncertain piece (pod->host reachability) is proven. Remaining
work is one focused fix on channel-Secret ownership: either have the declarative
path not claim the operator's Secret, or pre-create it with Helm ownership
metadata, or give mock mode its own instance name.

For comparison when it does run, live-LLM baselines are `network-policy`
5/0 in 255s and `security-boundaries` 13/0 in 353s.

---

# Cause 11: async log noise corrupts tool-result JSON

`callTool` execs a fresh Node process inside the orchestrator container. It
writes the tool result to stdout, then the orchestrator's fire-and-forget
`reconcile()` keeps logging to the SAME stdout:

```
{"name":"...","source":"admin-registered"}   <- the result
{"level":30,"time":...,"msg":"..."}          <- async log, appended
```

`JSON.parse` of the whole buffer dies at `position 153 (line 2 column 1)`.

Fixed by parsing the FIRST complete JSON value and ignoring the rest; throws
with the raw output if nothing parses.

**Verified:** `bootstrap-skill-registry` 7/7 -> **10/4**, JSON-parse errors
6 -> 0.

**Scope (CORRECTED):** an earlier note here said 8 files share this naive parse.
That conflated two different things. Most of those 8 parse `kubectl -o json`
output, which is clean and NOT at risk -- only output from a process exec'd
INSIDE the orchestrator container gets async log noise appended. Exactly one
other file (`bootstrap-status`) does that, and it is now fixed too. Real scope
was 2 files, not 8; no shared helper needed.

Remaining 4 failures in that file are unrelated: `expectedQuestions` matching, a
timestamp equality, a `removed` status, and a count -- to be triaged separately.

---

# Correction: `minikube-live-failures` was a PASS, not SETUP-FAIL

It executed **7/7 tests, 7 passed, 0 failed**. My sweep script
(`scripts/run-live-sequential.sh`) classified any log containing the string
`Unhandled Error` as SETUP-FAIL. The only match was kubectl's OWN port-forward
logger on teardown:

```
E0831 portforward.go:522] "Unhandled Error" err=... broken pipe
error: lost connection to pod
```

That is normal teardown noise, not a test failure. The classifier now treats
"tests ran, zero failed, at least one passed" as PASS before considering the
`Unhandled Error` heuristic.

**A measurement bug in my own harness misreported a passing file as failed** --
the same class of error I have been finding in the suite itself all session.
Corrected tally: 26 PASS (19 real + 7 vacuous), 25 FAIL, 0 SETUP-FAIL.

---

# Scorecard (20 files re-run, 32 at sweep baseline)

| | passed | failed | skipped |
|---|---|---|---|
| full-sweep baseline | 141 | 88 | 29 |
| current | **181** | **44** | 33 |
| delta | **+40** | **-44** | +4 |

**24 files now fully green** with real assertions (0 failed, >0 passed).

Half the original failures are gone. Caveats unchanged: composite figure, the
+4 skipped is `whatsapp` honestly guarded rather than fixed, and `Executed 0/0`
runs are excluded from the tally.

## Classifier false-negative audit

After finding that `minikube-live-failures` was mislabelled SETUP-FAIL by my own
sweep script, I re-checked **every** log for the same pattern (tests ran, zero
failed, at least one passed, but log contains `Unhandled Error`). Exactly **one**
file matched -- `failures` itself. Blast radius was 1, not systemic.

## Eleven causes: 8 harness, 3 product

| # | cause | kind |
|---|---|---|
| 1 | exec-into-orchestrator OOM (512Mi cgroup) | harness |
| 2 | wrong channel Deployment name (41 uses, 11 files) | harness |
| 3 | imessage/whatsapp assert on never-created resources | harness |
| 4 | oauth port-forward hot loop | harness |
| 5 | **`capabilities_update` published to wrong channel name** | **PRODUCT** |
| 6 | stale `awaiting-dialogue` state regex | harness |
| 7 | leaked port-forwards block globalSetup | harness |
| 8 | **admin registry writes never persisted (`saveDatabase`)** | **PRODUCT** |
| 9 | **frontmatter quotes not stripped** | **PRODUCT** |
| 10 | namespace-still-terminating races helm install | harness |
| 11 | async log noise corrupts tool-result JSON | harness |

Plus a twelfth found in my OWN harness: the sweep classifier that misreported a
passing file as failed.

## Remaining unattributed

`agent-catalog` (BLOCKED -- needs live Redis-stream capture),
`channel-telegram-bootstrap` (suspected model sensitivity),
`channel-upgrade`, `tool-pods`, `browser`, `execute-agent`, and residual
failures in `bootstrap-status` (4/2), `bootstrap-skill-registry` (10/4),
`channel-manifest-registry` (5/3), `capabilities` (10/1).

---

# BLOCKED item CLOSED — agent-job pods were never scheduled

The `agent-job-result` timeouts that had been BLOCKED since early in this
investigation are solved. Two reviewers correctly refused to guess and both
named the same missing evidence: a `kubectl describe` of the agent pod captured
**while it was alive** (the Job's TTL deletes it before the run ends). That
capture gave the answer immediately:

```
PodScheduled=False reason=Unschedulable
0/1 nodes are available: persistentvolumeclaim
  "kubeclaw-channel-http-groups" not found
```

The pod was created -- so tests logged "Job appeared" -- but **never scheduled**.
No container started, nothing could write to `kubeclaw:agent-job-result:<id>`,
and the tests burned their full 240-300s. No LLM-side theory could ever have
fitted this.

## Cause 13 (harness): bypass tests sent the channel TYPE, not the INSTANCE

7 files XADD to `kubeclaw:spawn-agent-job` with a hardcoded `'channel','http'`.
The orchestrator derives the agent job's PVC mounts from that field
(`channelPvcNames`, `src/k8s/ipc-redis.ts:337` -> `kubeclaw-channel-<v>-groups`),
but the PVC is created under the bootstrap INSTANCE name
(`src/k8s/ipc-redis-bootstrap.ts:472` -> `kubeclaw-channel-e2e-http-groups`).

**Nearly filed as a fifth PRODUCT defect.** Two sites build this name and the
type-vs-instance split is exactly the `capabilities_update` bug's shape. But
production is CORRECT -- `direct-llm-runner.ts:493` sends `KUBECLAW_CHANNEL`,
the instance name. Only the tests hardcoded the type. Checking what actually
populates the field before blaming the product is what kept this honest.

Same family as cause 2, in a form that fix missed: it rewrote `deployment/`,
`app=` and `pod/` selectors, not a Redis message field. 12 occurrences fixed.

### Verified

| file | before | after |
|---|---|---|
| `execute-agent` | 1/1/0 | **PASS 2/0/0** |
| `tool-pods` | 1/1/0 | **PASS 2/0/0** |
| `agent-catalog` | 1/3/0 | **PASS 4/0/0** |

# Scorecard

| | passed | failed | skipped |
|---|---|---|---|
| full-sweep baseline | 141 | 88 | 29 |
| current | **191** | **34** | 33 |
| delta | **+50** | **-54** | +4 |

**30 of 52 files fully green** with real assertions (up from 19).
**61% of the original failures are gone.**

## Thirteen causes: 9 harness, 4 product

| # | cause | kind |
|---|---|---|
| 1 | exec-into-orchestrator OOM | harness |
| 2 | wrong channel Deployment name (selectors) | harness |
| 3 | imessage/whatsapp assert on never-created resources | harness |
| 4 | oauth port-forward hot loop | harness |
| 5 | **`capabilities_update` sent to wrong channel name** | **PRODUCT** |
| 6 | stale `awaiting-dialogue` regex | harness |
| 7 | leaked port-forwards block globalSetup | harness |
| 8 | **admin registry writes never persisted** | **PRODUCT** |
| 9 | **frontmatter quotes not stripped** | **PRODUCT** |
| 10 | namespace-still-terminating races helm install | harness |
| 11 | async log noise corrupts tool-result JSON | harness |
| 12 | **tool jobs pinned to `gpt-4o` via a dead secret key** | **PRODUCT** |
| 13 | bypass tests send channel TYPE not INSTANCE | harness |

Plus one in my own sweep tooling (classifier misreporting a pass as a failure).

---

# Cause 13 closed out: 4 files fixed, 0 regressions

| file | before | after |
|---|---|---|
| `execute-agent` | 1/1/0 | **PASS 2/0/0** |
| `tool-pods` | 1/1/0 | **PASS 2/0/0** |
| `agent-catalog` | 1/3/0 | **PASS 4/0/0** |
| `combined-journey` | 4/2/0 | **PASS 6/0/0** |
| `failures` | 7/0/0 | 7/0/0 (no regression) |
| `places-search` | 1/0/0 | 1/0/0 (no regression) |
| `bash-echo` | 1/0/0 | 1/0/0 (no regression) |

The three already-green files were re-run deliberately: the fix edited them, and
a change that touches a passing file has to be shown not to break it. Two
regressions earlier this session came from exactly that blind spot.

# Scorecard

| | passed | failed | skipped |
|---|---|---|---|
| full-sweep baseline | 141 | 88 | 29 |
| current | **193** | **32** | 33 |
| delta | **+52** | **-56** | +4 |

**31 of 52 files fully green** (was 19). **64% of the original failures gone.**

## Remaining: 13 files, 32 failures

| file | p/f/s |
|---|---|
| `bootstrap-skill-registry` | 10/4/0 |
| `channel-upgrade` | 1/5/0 |
| `minikube-live` | 3/4/0 |
| `bootstrap-audit` | 8/3/0 |
| `channel-manifest-registry` | 5/3/0 |
| `channel-telegram-bootstrap` | 2/3/0 |
| `bootstrap-status` | 4/2/0 |
| `channel-imessage-bootstrap` | 1/2/0 |
| `channel-irc-bootstrap` | 4/2/0 |
| `bootstrap-hash-mismatch` | 4/1/0 |
| `capabilities` | 10/1/0 |
| `orchestrator-restart` | 4/1/0 |
| `bootstrap-timeout` | 0/1/0 |

Mostly 1-3 failures per file now, with siblings passing -- so the remaining
faults are narrow and specific rather than infrastructural. `channel-upgrade`
(1/5) and `minikube-live` (3/4) are the two worth attacking next.

---

# Scorecard: 199 / 26 / 33

| | passed | failed | skipped |
|---|---|---|---|
| baseline | 141 | 88 | 29 |
| current | **199** | **26** | 33 |
| delta | **+58** | **-62** | +4 |

**33 of 52 files fully green** (was 19). **70% of the original failures gone.**

## Causes 14 and 15

**14 (harness): live Redis URL never reached the shared gate.** `e2e/setup.ts`'s
`getRedisUrl` falls back to `redis://localhost:6379`; the live suite forwards
Redis to 16381 with credentials. `channel-upgrade` therefore skipped all 6 tests
and reported **0 failed** -- the fifth distinct way this suite yields a zero-work
result that reads as a pass. globalSetup now publishes
`process.env.KUBECLAW_REDIS_URL`. Audited every sweep log afterwards: only this
one file was ever affected, so the baseline was NOT understated.

**15 (harness): irc test exec'd a container that does not exist.** `kind=http`
capability pods name their container after the component -- `capability-http`
(`src/capabilities/builders/http.ts:11`). The test used `'capability'`, so every
exec failed silently: the ircd log scrape returned `[]` and `POST /irc/inject`
reported an EMPTY error. Diagnosed hours earlier by a reviewer; verified against
the builder source and live failure text before applying rather than trusting
the stale recommendation. `channel-irc-bootstrap` 4/2 -> **6/0 PASS**.

## Remaining: 11 files, 26 failures

| file | p/f/s |
|---|---|
| `channel-upgrade` | 1/5/0 |
| `bootstrap-skill-registry` | 10/4/0 |
| `bootstrap-audit` | 8/3/0 |
| `channel-manifest-registry` | 5/3/0 |
| `channel-telegram-bootstrap` | 2/3/0 |
| `bootstrap-status` | 4/2/0 |
| `channel-imessage-bootstrap` | 1/2/0 |
| `bootstrap-hash-mismatch` | 4/1/0 |
| `bootstrap-timeout` | 0/1/0 |
| `capabilities` | 10/1/0 |
| `orchestrator-restart` | 4/1/0 |

`channel-upgrade` is the only file still failing more than it passes.

---

# Cause 16 (PRODUCT, real) — but NOT the cause of channel-upgrade's failures

`src/k8s/ipc-redis-bootstrap.ts:375` patched the Deployment with `pvcName`
(the unversioned base name, identical to the PVC it already had) instead of
`jobPvcName` (the new versioned PVC), which was already in scope and used
correctly at line 307. `upgrade_channel`'s blue-green swap was therefore a
**no-op that reported success** and then scheduled the still-mounted old PVC
for deletion.

Two existing unit tests had **enshrined the bug as correct** -- one titled
`'calls patchDeployment ... (from pvcName)'`, another hardcoding the same wrong
string while the correct value sat in a variable in the same test. Both were
green for the wrong reason, which is why no unit test ever caught this.

Fix applied and committed (`32ecbd1`); 785/785 `src/k8s` tests pass.

## The fix did NOT change the live result

`channel-upgrade` is still **1 passed / 5 failed** with the orchestrator image
rebuilt and the failures byte-identical. So the reviewer's cascade story --
plausible, and built on a genuine defect -- is **not** what these tests hit.

The evidence that reframes it:

```
expected exactly one upgrade Job, found : expected +0 to be 1
```

**Zero upgrade Jobs are created.** That is upstream of everything: with no Job,
the swap is never attempted and the PVC name at line 375 is never reached. The
real cascade begins at Job creation, not at the patch.

Cause 16 is retained as a genuine latent defect -- it would have bitten the
moment the upgrade path started working -- but it is explicitly NOT credited
with these failures. Next step is to find why `upgrade_channel` creates no Job.

**Rule this re-earns:** a fix passing its unit tests, and even being a verified
real bug, is not evidence that it explains the failure you were chasing.

---

# Cause 17 (PRODUCT): the upgrade PVC patch was rejected with HTTP 400

Found by capturing orchestrator logs DURING a live run (the failure leaves no
artefact afterwards):

```
runUpgrade: upgrade Job created          <- Jobs ARE created
commit_channel_config failed
  ApiException HTTP 400
  error decoding patch: json: cannot unmarshal object into Go value of
  type []handlers.jsonPatch
```

`patchRuntimePvc` (`src/skills/orchestrator/channel-setup.ts`) sent a
strategic-merge-patch OBJECT, but `@kubernetes/client-node`'s `patch*` methods
default to `application/json-patch+json`, which expects a JSON Patch ARRAY.
Every patch was rejected, so the Deployment's runtime volume was NEVER
repatched -- the blue-green upgrade silently did nothing.

`src/per-group-capabilities/k8s-client.ts:243` already documents this exact
trap and sidesteps it via replace-on-scale. `patchRuntimePvc` never got the
same treatment.

**This corrects two of my own earlier readings:**
- "Zero upgrade Jobs are created" -- WRONG. The log shows `upgrade Job created`.
  The Job-count assertion fails late, against corrupted state.
- Cause 16 (PVC name) was a genuine defect but could never have fixed anything,
  because the patch it corrected was rejected outright before the name mattered.
  **Two real bugs stacked on the same call**, and only shipping the first and
  watching it NOT work exposed the second.

## Verified

`channel-upgrade` 1/5 -> **2/4**, and the `Deployment runtime volume did not
switch` assertion is **gone** (0 occurrences, was 3). Mechanism confirmed, not
just the count.

Also: I committed the fix while a unit test was red (the test mocks
`@kubernetes/client-node` wholesale, so the new `PatchStrategy` /
`setHeaderOptions` imports were undefined). Caught on the follow-up run and
fixed; 917/917 pass.

## Remaining in channel-upgrade (4)

```
old PVC ... was not deleted within the grace period
new versioned PVC ...-v3 did not appear
Test timed out in 120000ms
expected exactly one upgrade Job, found 0
```

The grace-period test genuinely waits 340s against the production 300s default,
so it is not a test-timing bug. Next step is a live capture of whether the old
PVC is stuck `Terminating` behind the `pvc-protection` finalizer (still mounted)
or was never issued a delete at all -- those have different fixes. Note also
that `scheduleOldPvcDeletion` uses an in-process `setTimeout`, so an
orchestrator restart during the grace window silently drops the deletion.

---

# Cause 18 (harness): "deleted" vs "gone" -- the old-PVC probe could not tell them apart

Captured live, sampling PVC phase every 10s through a run:

```
[02:28:11] ...chan-upgrade-runtime  Bound         4s
[02:42:19] ...chan-upgrade-runtime  Terminating  14m
```

`scheduleOldPvcDeletion` works correctly -- the delete IS issued on schedule and
the PVC reaches Terminating. It then sits behind the `pvc-protection` finalizer
while anything still references it. The test asserted **full absence**, so
`!resourceExists()` never became true and it failed on CORRECT behaviour.

I had framed this as two possibilities (stuck behind the finalizer, or never
issued). It is neither cleanly: the delete succeeds AND the object persists.
Those only look contradictory until "delete issued" is separated from "object
gone" -- and only sampling phase over time distinguishes them.

The suite already had the rule, in
`minikube-live-bootstrap-timeout.test.ts`'s `waitForResourceCleanup`:
404 -> fully gone; `deletionTimestamp` set -> delete issued. `channel-upgrade`
had simply never adopted it.

## channel-upgrade: three stacked faults, cleared in order

| fix | result |
|---|---|
| (16) PVC name -- real, but unreachable | 1/5 (no change) |
| (17) patch strategy: HTTP 400 rejection | **2/4**, `did not switch` gone |
| (18) accept Terminating as deleted | **3/3** |

Each fault was invisible until the one in front of it was cleared. Cause 16 in
particular could never have changed anything on its own, because the patch it
corrected was rejected before the name was read.

# Scorecard

| | passed | failed | skipped |
|---|---|---|---|
| baseline | 141 | 88 | 29 |
| current | **201** | **24** | 33 |
| delta | **+60** | **-64** | +4 |

**33 of 52 files fully green. 73% of the original failures gone.**

## Eighteen causes: 12 harness, 6 product

The six product defects, all silent failures:
1. `capabilities_update` published to a channel name nobody subscribes to
2. admin registry writes never persisted (lost on every restart)
3. frontmatter quotes not stripped -> registration always rejected
4. tool jobs pinned to `gpt-4o` by a secret key that does not exist
5. `upgrade_channel` patched the Deployment to the PVC it already had
6. that same patch rejected with HTTP 400 (wrong patch strategy)

---

# Cause 19 (PRODUCT, real) — but again NOT the cause of the remaining failures

`runUpgrade` sets `activeBootstraps[`${instanceName}:upgrade`]`
(`src/k8s/bootstrap-runner.ts:907`) and nothing ever deletes it.
`cleanupBootstrapResources` removes only the bare `instanceName` key (line 1091).
Verified by grepping every mutation of that map: **two sets, one delete**, and
the delete does not cover the upgrade key.

Impact: after one successful upgrade, every later upgrade of that channel hits
the concurrent-rejection guard and returns `alreadyInProgress: 'upgrade'` for
the rest of the orchestrator's lifetime. `upgrade_channel` worked exactly ONCE
per channel per process, silently.

Fixed and committed (`e2c25dc`); 785/785 `src/k8s` tests pass.

**It did not change the live result.** `channel-upgrade` remains 3/3 with
byte-identical failures after an orchestrator rebuild.

## Naming the pattern honestly

Two consecutive hypotheses on this file were **real, verified defects that were
not the cause**:

| cause | real? | fixed the tests? |
|---|---|---|
| 16 PVC name | yes | no — patch was rejected before the name was read |
| 19 leaked upgrade lock | yes | no — result unchanged |

Both were found by reasoning from plausible mechanism. The two that DID move the
needle (17 patch strategy, 18 Terminating-vs-gone) were both found by **capturing
live evidence** — the orchestrator's own error text, and the PVC's phase sampled
over time.

The lesson is not "stop finding adjacent bugs" — cause 19 would have bitten any
user upgrading a channel twice. It is that on this file, mechanism-reasoning has
a 0/2 record and live capture has a 2/2 record, so the next step should be
capture, not another theory.

## Remaining 3 (all in the v2->v3 cycle)

```
new versioned PVC ...-runtime-v3 did not appear
Test timed out in 120000ms
expected exactly one upgrade Job, found 0
```

Next step: capture, during a live run, what the SECOND upgrade attempt does —
orchestrator logs filtered to the v2->v3 window, plus `kubectl get jobs -w`.
Do not theorise further before that evidence exists.

---

# Cause 19 corrected: the fix was in the wrong function, and it DID work once moved

My first lock fix (`e2c25dc`) put the delete in `cleanupBootstrapResources`.
That function's own log line says "cleanup for timed-out bootstrap" -- it is the
TIMEOUT path. On a successful upgrade it never runs, so the fix was **inert**.

The live capture is what proved it: `runUpgrade: upgrade already in progress`
still appeared 3x *after* that fix was deployed. Without the capture I would have
concluded the lock leak was not the cause, when in fact the fix had simply never
executed. **"Fix didn't work" and "fix never ran" are indistinguishable from the
outside.**

Moved to the success path (`22f51e6`): `processCommitChannelConfig`'s upgrade
branch, which released only the bare instance key.

## The pass count did not move -- but the failures did

| before | after |
|---|---|
| `v3 PVC did not appear` | `v3 PVC should have been deleted on MANIFEST_DIVERGENCE` |
| `Test timed out in 120000ms` | `rejected upgrade Job was not cleaned up` |
| `exactly one upgrade Job, found 0` | unchanged |

The v3 PVC now **appears**, so the second upgrade genuinely runs. Both files
stayed at 3/3, which read as "no progress" until the failure TEXT was compared.

**Rule: a file that fails with a DIFFERENT error after a fix is not stuck -- it
is a stack being worked through.** Comparing counts alone would have discarded a
working fix here.

## channel-upgrade: five stacked faults so far

| # | fault | effect |
|---|---|---|
| 16 | PVC name (base instead of versioned) | real, but unreachable |
| 17 | patch strategy -> HTTP 400 | swap never applied |
| 18 | probe could not tell deleted from gone | failed on correct behaviour |
| 19a | lock released only on timeout path | fix inert |
| 19b | lock released on success path | v2->v3 now runs |

Remaining: the MANIFEST_DIVERGENCE cleanup path (v3 PVC not deleted, rejected
Job not cleaned up). Same discipline applies -- capture before theorising.

---

# STOPPING work on channel-upgrade — results are oscillating, not converging

After seven fixes to this one file the pass count is going **backwards and
sideways**, with a different failure set each run:

| run | result | failures |
|---|---|---|
| after cause 18 | 3/3 | v3 PVC absent, timeout, Job count |
| after 19b (success-path release) | 3/3 | divergence cleanup x2, Job count |
| after divergence assertions | **4/2** | ALREADY_IN_PROGRESS, Job count |
| after divergence-path release | **3/3** | inspector exec on completed pod, ALREADY_IN_PROGRESS, **two PVCs (v2 + v4)** |

The last run is the tell: releasing the lock on the divergence path let MORE
upgrades proceed, producing a v4 PVC and breaking a different assertion that
expects exactly one. Meanwhile the test at line 770 legitimately **expects**
`ALREADY_IN_PROGRESS` for genuine concurrency, so the lock is load-bearing --
release it too eagerly and that test breaks instead.

**Diagnosis: this file's tests share mutable cluster state** (accumulating
versioned PVCs, a single long-lived instance, an orchestrator-process-scoped
lock). Each fix shifts *which* test fails rather than reducing the count. That
is not a stack being worked through -- it is coupling.

## What is solid regardless

Five genuine product defects were found via this file and are fixed, unit-tested
and independently verified:

| cause | defect |
|---|---|
| 16 | upgrade patched the Deployment to the PVC it already had |
| 17 | that patch rejected with HTTP 400 (wrong patch strategy) |
| 19a/b | upgrade lock released only on the timeout path (inert), then on success |
| 19c | ...and not on the MANIFEST_DIVERGENCE path either |

Causes 17 and 18 are confirmed by disappearance of their specific symptoms.

## Recommendation (needs human judgement, not another patch)

The file needs **test isolation**, not more production fixes: either a fresh
instance name per test, or an explicit ordering contract with cleanup between
cases. Deciding that is a design call about what the suite intends to guarantee.

Continuing to patch a file whose tests are coupled is how a confidently-wrong
"fix" gets shipped. Recording state and stopping.

---

# Scorecard: 202 / 23 / 33

| | passed | failed | skipped |
|---|---|---|---|
| baseline | 141 | 88 | 29 |
| current | **202** | **23** | 33 |
| delta | **+61** | **-65** | +4 |

**34 of 52 files fully green** (was 19). **74% of the original failures gone.**

## Cause 20: "delete issued" vs "object gone" -- found in FOUR places

`bootstrap-hash-mismatch` 4/1 -> **5/0 PASS** after applying the same rule used
three times already. Sites fixed:

1. `channel-upgrade` grace-period test
2. `channel-upgrade` MANIFEST_DIVERGENCE PVC
3. `channel-upgrade` MANIFEST_DIVERGENCE Job
4. `bootstrap-hash-mismatch` Job + PVC

A reviewer proposed this fix for site 4 hours before I applied it, while I fixed
the same fault three times elsewhere. **Recommendations in reports I had already
read went unactioned** -- worth a checklist next time rather than re-deriving.

## Remaining 10 files, 23 failures

| file | p/f/s | note |
|---|---|---|
| `bootstrap-skill-registry` | 10/4/0 | |
| `bootstrap-audit` | 8/3/0 | |
| `channel-manifest-registry` | 5/3/0 | |
| `channel-telegram-bootstrap` | 2/3/0 | LLM-behaviour assertions |
| `channel-upgrade` | 3/3/0 | **STOPPED -- tests are coupled, needs isolation** |
| `bootstrap-status` | 4/2/0 | |
| `channel-imessage-bootstrap` | 1/2/0 | no bootstrap exists for this channel |
| `bootstrap-timeout` | 0/1/0 | |
| `capabilities` | 10/1/0 | capability REMOVE notification |
| `orchestrator-restart` | 4/1/0 | capabilities_update after restart |

`capabilities` and `orchestrator-restart` share a symptom family with the
confirmed `capabilities_update` addressing defect (cause 5): install and update
are fixed, but REMOVE and POST-RESTART are separate paths. That is a hypothesis
-- on this codebase, mechanism-reasoning is 0/2 and live capture 4/4, so it
needs capture before anyone edits code.

---

# capabilities `temp-mcp-remove`: NOT a product bug (capture-established)

Hypothesis was that capability REMOVE shared the `capabilities_update`
addressing defect (cause 5). **Live dual-sided capture refutes that.**

Channel pod logs contain:
```
"channel":"kubeclaw:control:e2e-http"      <- both subscriptions present
"channel":"kubeclaw:control:http"             (cause 5 fix working)
MCP servers reconfigured from capabilities_update
temp-mcp-remove                            <- the marker DOES appear
```

Orchestrator logs contain:
```
"msg":"Capability removed"
"msg":"Capability removed via stream"
```

So the remove path works end to end and the string the test greps for is
present. Also verified: `'Synced capabilities to local DB'` exists at
`src/channel-runner.ts:388` (the test's comment cites line 225 -- stale, but
the target string is real), and the poll already uses `--tail=5000`.

The remaining failure is therefore in the **narrow post-removal condition**:
the test wants a sync line whose pino `time` is after the removal XADD AND
which omits `removeName`. That is a test-logic question, not a missing
notification.

**Recorded so the next person does not re-run the cause-5 hypothesis.** It is
disproven: capture 5/5, mechanism-reasoning still 0/2.

---

# CORRECTION: my capabilities analysis was wrong on two counts

The entry above claiming "capture refutes the remove-path hypothesis" is
**unsound**, and the framing that led to it was wrong.

**1. Wrong assertion identified.** The sole failure is `firstSyncSeen`
(`e2e/minikube-live-capabilities.test.ts` ~772), which waits for the sync log
after **INSTALLING** a capability that happens to be *named* `temp-mcp-remove`.
It throws before the removal XADD is ever sent. I matched on the word "remove"
in the capability's NAME and concluded the removal path was implicated. **The
test never reaches removal.**

**2. The capture could not have tested the claim.** `/tmp/cap-remove.sh` grepped
for `"channel":"kubeclaw:control:..."`, `MCP servers reconfigured`,
`capabilities_update` and `temp-mcp-remove` -- but **never for
`Synced capabilities to local DB`**, which is the string the test actually waits
for (`src/channel-runner.ts:388`). Its absence from that capture proves nothing.
No saved artifact has ever captured that line.

So the earlier "5/5 for capture" claim is really 4/5 plus one capture that was
mis-aimed. **A capture is only evidence for what it actually greps for** -- the
same failed-measurement trap this investigation has hit repeatedly, this time in
my own instrumentation.

Additional static findings (do not re-derive):
- `syncCapabilitiesToLocalDb`'s `'mcp'` case (`channel-runner.ts:322-330`) has no
  skip path; the log at :388 fires unconditionally once per call.
- `installCapability` -> `notifyAllChannels()` (`registry.ts:265-282`) broadcasts
  immediately after `applySpec`, with no readiness wait.
- `registry.ts:333` logs `'Published capabilities_update'` at **debug** level, so
  the default `info` level suppresses it -- no existing capture could ever have
  shown whether the orchestrator published.

**Correct next capture:** run this file alone while tailing the channel pod for
`Synced capabilities to local DB|temp-mcp-remove`, with orchestrator
`LOG_LEVEL=debug` to surface `Published capabilities_update`.

# `orchestrator-restart`: BLOCKED, with the mechanism narrowed

Not a repeat of cause 5 -- the restart path (`src/index.ts:1324` ->
`startCapabilitySubsystem()` -> `registry.ts:348-351`) uses the same fixed
dual-channel addressing. `reconcileAllOnStartup` is try/caught per spec and
cannot block the notify.

What is different: tests #1-4 verify via request/response contracts; **test #5 is
the only one depending on bare Redis PUB/SUB**, which has no durability or
replay -- any gap between publish and subscribe leaves no trace. Test #1 also
leaks a capability (`rst-cap-*`) that is never cleaned up, so every later restart
reconciles more state before publishing.

Needs the same debug-level capture. No speculative fix applied.

# `bootstrap-timeout`: FIXED (harness)

`POST /chat returned 429`. `src/admin-shell.ts:2745-2747` is single-flight per
user and `inProgress.delete` (:2787) only runs after the ENTIRE agentic turn
resolves -- including the LLM's post-tool-call reply, not just the tool call.
The test's Step 5 fires a second `/chat` for the same user without confirming
Step 1's turn finished. The guard is correct production behaviour; the test
assumed a wait was "surely enough". Now retries on 429 (3s poll, 30s cap),
additive only.

---

# Cause 21 (harness): bootstrap-timeout 429 — FIXED, 0/1 -> **1/0 PASS**

Admin `/chat` is single-flight per user (`src/admin-shell.ts:2745`) and
`inProgress.delete` (:2787) only runs after the ENTIRE agentic turn resolves,
including the LLM's reply — not just the tool call. The test fired a second
`/chat` for the same user without confirming the first had finished. The guard
is correct production behaviour; the test assumed a fixed wait sufficed. Now
retries on 429.

# `capabilities`: narrowed to a specific missing log line (still 10/1)

Correctly-aimed capture (greping the string the test ACTUALLY waits for):

```
Synced capabilities to local DB   -> 0 occurrences in the channel pod
temp-mcp-remove                   -> present
```

So the assertion waits for a line that is **never emitted** during the run.
The call site is `src/channel-runner.ts:207`, wrapped in try/catch; on failure
it logs a WARN `'Failed to mirror capabilities to local DB'` instead of the INFO
line at :386.

**What is established:** the success line is absent from the channel pod.

**What is NOT established:** whether the warn fires. My capture greped only for
the success string, so I cannot distinguish:
  (a) `syncCapabilitiesToLocalDb` throws  -> warn present, info absent
  (b) it is never called at all           -> neither present

**This is the second time my own capture was too narrow.** First it omitted the
success string entirely; now it omits the failure string. The rule that keeps
being re-learned: **a capture must grep for the failure path as well as the
success path**, or its silence is ambiguous.

**Exact next capture:** tail the channel pod for
`Synced capabilities to local DB|Failed to mirror capabilities` during a run of
this file alone. One of those two decides it. If neither appears, the whole
`capabilities_update` handler is not running and the question moves upstream.

---

# Cause 22 (PRODUCT): `syncCapabilitiesToLocalDb` throws on EVERY capabilities_update

Third capture attempt, greping BOTH paths, gives an unambiguous answer:

| channel-pod log line | count |
|---|---|
| `Failed to mirror capabilities to local DB` | **138** |
| `MCP servers reconfigured from capabilities_update` | 137 |
| `Synced capabilities to local DB` | **0** |

`syncCapabilitiesToLocalDb` (`src/channel-runner.ts:270`) throws on **every
single** `capabilities_update` — 138 failures against 137 reconfigures. The
throw is swallowed by the try/catch at `channel-runner.ts:206-212` into a warn
whose own text states the consequence:

> "Failed to mirror capabilities to local DB — RAG provider may still resolve to
> NullRagProvider"

**Impact beyond the test: capabilities are never mirrored into the channel pod's
local DB, so RAG silently degrades to NullRagProvider in every channel pod.**
Nothing fails loudly; the warn is the only trace, and it has presumably been
firing in production since this path was written.

The e2e failure (`capabilities` 10/1) is a *symptom* — the test waits for a log
line that a throwing function never reaches.

## Proven vs suspected

**Proven:** the function throws 100% of the time; the success log never emits.

**Suspected, NOT confirmed:** the throw site. `new URL(entry.endpoint)`
(`channel-runner.ts:~287`) is the only unguarded throwing call in the visible
path — `new URL()` raises `TypeError: Invalid URL` for anything without a
scheme, e.g. a bare `host:port` endpoint. The namespace was torn down before the
`err` field could be extracted.

**Next step:** capture one full `Failed to mirror capabilities` line WITH its
`err.type`/`err.message`/`err.stack` while the pod is alive. That names the
throw site outright.

## Why this took three captures

1. First capture greped `MCP servers reconfigured` and `temp-mcp-remove` — never
   the string the test waits for. Silence proved nothing.
2. Second capture added the success string but not the failure string. Silence
   was still ambiguous between "throws" and "never called".
3. Third capture greped BOTH. Answer in one run.

**A capture must include the failure path, or its silence means nothing.** Three
attempts to learn a rule this investigation had already learned about the
product's own probes.

## Cause 22 root cause CONFIRMED — and my hypothesis was wrong

Captured error object from the live channel pod:

```
TypeError: Cannot read properties of undefined (reading 'match')
    at syncCapabilitiesToLocalDb (channel-runner.js)
    at handleCapabilitiesUpdate
```

The throw is `entry.endpoint.match(...)` (`src/channel-runner.ts:285`) with
**`entry.endpoint` undefined**.

**My hypothesis was `new URL(entry.endpoint)` throwing `Invalid URL` on a
scheme-less endpoint.** Wrong — it never reaches `new URL`; it dies one line
earlier on a field that is not present at all. Reading the code made the wrong
line look obvious; the captured stack named the right one immediately.

**The contract mismatch:**
- Channel side: `DiscoveryEntryLite` (`channel-runner.ts:249-253`) declares
  `endpoint: string` as REQUIRED.
- Publisher (`capabilities/registry.ts:326-337`) sends
  `[...getEntriesForChannel(channelName).filter(kind!=='mcp'),
    ...await getMcpEntriesAsync(channelName)]`.

At least one of those two sources emits entries with no `endpoint`, so the
channel's very first field access throws — on **every** update, 138/138.

**Impact:** capabilities are never mirrored into the channel pod's local DB.
RAG silently degrades to `NullRagProvider` in every channel pod, in production,
with only a warn as evidence.

**Fix belongs on whichever side owns the contract** — either the publisher
always populates `endpoint`, or `DiscoveryEntryLite` marks it optional and the
consumer guards. That is a design call about which side is authoritative, and it
needs a decision rather than a guess. **Not applied.**

### RESOLVED 2026-09-01 — commit `88717f2`

The ownership question answered itself from source; it was never a design
call. `src/capabilities/types.ts:341-348` documents the publisher's intent
verbatim:

> Endpoint is intentionally absent -- group-scoped capabilities resolve their
> endpoint per-call via the discovery RPC (orchestrator scales the per-group
> Deployment up on demand).

So `GroupMcpEntry` (`kind: 'mcp-group'`) omitting `endpoint` is correct by
design. The consumer's `DiscoveryEntryLite` (`channel-runner.ts:249`) declared
`endpoint: string` **required for every kind** -- that is the bug. Consumer
owns it; the publisher needed no change.

The switch in `syncCapabilitiesToLocalDb` already ends in `default: continue`,
so endpointless kinds were never persisted by this function anyway. The only
defect was ORDERING: the endpoint parse ran before the kind dispatch, so an
entry the function was about to skip threw out of the entire loop and took
every sibling capability with it.

Fix: one guard (`if (typeof entry.endpoint !== 'string') continue;`) ahead of
the parse, plus `endpoint?: string` on the lite type to match the publisher.

Red-green verified in `src/channel-runner.sync.test.ts`: with the guard
removed the new test fails with the exact production string
`TypeError: Cannot read properties of undefined (reading 'match')`.
Full suite 3851/3851, `tsc --noEmit` clean.

Live re-run of `minikube-live-capabilities.test.ts` in progress to confirm
`Synced capabilities to local DB` goes from 0 to non-zero in the channel pod.


Minimum defensive change regardless: `syncCapabilitiesToLocalDb` should skip and
warn per-entry rather than letting one malformed entry abort the whole sync —
one bad entry currently discards every good one.

---

# Session 2026-09-01

## Cause 22 — RESOLVED (`88717f2`), but my attribution was WRONG

Fix is correct and independently re-verified (guard reverted -> exact
production `TypeError` reproduces; tsc clean; 3854/3854 unit).

**Two claims I made and had to retract**, both caught by the reviewer subagent:

1. **"capabilities went 7/4 -> 11/0, so cause 22 fixed 4 tests."** False. The
   *current* baseline was **10/1** (this file, lines 654/1102/1153/1500/1674);
   7/4 was a stale figure from an earlier fix round. The real delta is **+1**.
2. **"capability-lifecycle went 1/3 -> 4/4."** False. It was already
   **PASS 4/0/0, reproduced twice** (line 653). I compared against a superseded
   baseline and then cited the old run's 37-66s durations as "proof" the fix
   collapsed them to 7s. Those durations belonged to a state fixed days ago.

Both errors have the same shape: **I diffed against the first baseline I found
by grepping, not the most recent one.** When a file has been re-run a dozen
times this file contains a dozen scorecards for it. Always take the LAST.

### Unresolved: what actually emitted the endpointless entry

`endpointFor` (`registry.ts`) unconditionally returns a template literal, and
every arm of `specToDiscoveryEntry` sets `endpoint`. So `GroupMcpEntry` is the
*only* structurally possible source -- confirmed independently by the reviewer
and by me. But no e2e test installs a group-scoped `kind:'mcp'` capability
(`echo`, the only shipped per-group builder, is `kind:'http'`), and the live
namespace is created fresh by `helm install`.

So the mechanism that produced the captured live throw in a fresh e2e namespace
is **still unexplained**. The throw itself is not in doubt -- it was captured
from a running pod with a full stack. Possibilities not yet excluded: the
capture came from the long-lived `kubeclaw` namespace rather than the e2e one.

**Do not cite the e2e result as proof of cause 22.** The guard is justified on
its own terms (a live stack trace + red-green), not by the suite going green.

Follow-up applied: the guard now calls `deleteCapability(entry.name)` before
`continue`, mirroring the `hook` branch, so a name-preserving scope flip
(cluster mcp -> group mcp) cannot strand a stale row in the mirror.

## Cause 23 — RAG/Qdrant can never start non-root (`36b5a40`) — PRODUCT DEFECT

`renderContainerSecurity` (`builders/common.ts`) defaults every capability
container to `runAsUser 1000`. Qdrant's default snapshots_path is `./snapshots`
= `/qdrant/snapshots`, **outside** the PVC mount. The published image is built
`USER_ID=0`, so that dir is not pre-created and `/qdrant` is root-owned.
Qdrant panics on startup (`PermissionDenied` creating `./snapshots/tmp`) and
never reaches Ready.

Verified directly against `qdrant/qdrant:latest`:

| invocation | result |
|---|---|
| `--user 1000:1000` | panic, PermissionDenied |
| `--user 1000:1000`, storage mount chmod 0777 | **still panics** |
| `--user 1000:1000` + `QDRANT__STORAGE__SNAPSHOTS_PATH=./storage/snapshots` | HTTP listening on 6333 |

The middle row is the important one: it rules out PVC ownership, and therefore
**refutes the fsGroup theory written into `minikube-live-rag.test.ts`'s own
assertion message**. `renderPodLevel` does wire fsGroup correctly, and
minikube's hostpath provisioner already creates PV dirs 0777. Another entry for
the "in-file post-mortem comments are confidently wrong" ledger -- this one had
been sending investigators at the wrong subsystem from inside the failure text.

## Scorecard

| file | before | after |
|---|---|---|
| `capabilities` | 10/1/0 | **11/0/0** (reproduced twice) |
| `rag` | 0/0/3, beforeAll fail | **3/3/0** |
| `capability-lifecycle` | 4/0/0 | 4/0/0 (unchanged, already green) |

## Cause 24 + transcription — THREE stacked bugs (0/4 skipped -> 4/4 PASS)

`minikube-live-transcription` was documented in its own source as
environmentally impossible: *"On a GPU-less node Whisper requires too much CPU
time to load - this is expected. Provide a GPU node or use a stub STT image."*
**Every clause of that was wrong.** No GPU is needed and the test now passes on
this CPU-only minikube. Three independent bugs were stacked behind it, each
invisible until the one in front was removed:

1. **`HOME` unset -> PermissionError (PRODUCT, `783a162`).** Whisper caches to
   `~/.cache/whisper`; with HOME unset `~` is `/`, so under the builder's
   default `runAsUser 1000` the download died on `/.cache`. Proven in docker:
   root downloads fine, UID 1000 raises `PermissionError: '/.cache'`,
   UID 1000 + `HOME=/tmp` serves traffic.
2. **Probes pointed at `/health`, which this image 404s (HARNESS).** Verified
   against the running image: `/health` and `/healthz` -> **404**, `/docs` ->
   **200**. The builder's default healthPath is `/health`, so readiness AND
   startup could never succeed no matter how long anything waited. This alone
   made the test unpassable and fully explains the original "never Ready".
3. **512Mi memory limit -> OOMKilled (HARNESS).** Only visible AFTER fixing #2:
   with a probe path that works the container gets far enough to load torch,
   then dies `exitCode 137 / OOMKilled`. The first run showed 0 restarts and no
   OOM precisely because it never got that far.

### Two process lessons

**A wrong diagnosis in a comment is worse than no comment.** This one asserted
GPU, CPU-time and OOM. The OOM claim was accidentally half-right but for the
wrong reason, which is the most misleading outcome of all -- it would have
"confirmed" the GPU theory to anyone who checked only the exit code.

**Silently-ignored config cost a full run.** `CapabilityResources` is FLAT
(`cpuLimit`, `memoryLimit`, ...). I first passed the nested K8s shape
(`{requests:{},limits:{}}`); it was accepted, persisted and **silently
dropped**, and the pod kept its 500m/512Mi defaults. Nothing warned. Worth
considering a validator that rejects unknown keys on an install spec.

## Scorecard (cumulative this session)

| file | before | after |
|---|---|---|
| `capabilities` | 10/1/0 | **11/0/0** (twice) |
| `rag` | 0/0/3 beforeAll fail | **3/3/0** |
| `transcription` | 0/0/4 beforeAll fail | **4/4/0** |
| `capability-lifecycle` | 4/0/0 | 4/0/0 (was already green) |

Product defects fixed: 22 (endpoint guard), 23 (Qdrant snapshots), 24 (STT HOME).

## `orchestrator-restart` 4/1 -> 5/5 PASS — cause UNATTRIBUTED

All 5 pass, including the previously-blocked "capabilities_update arrives at
channel pod within 30 s of orchestrator restart".

**I am not claiming cause 22 fixed this.** That test matches
`/capabilities_update|MCP servers reconfigured from capabilities_update/i` --
NOT `Synced capabilities to local DB`. The four-way capture showed
"MCP servers reconfigured from capabilities_update" firing **137** times while
sync failed 138 times, so this assertion was satisfiable throughout the bug.

Candidates: the image rebuild shipping accumulated fixes, or it was timing
sensitive all along. Recorded as green, cause unknown. It no longer needs the
`LOG_LEVEL=debug` capture it was blocked on.

## `channel-telegram-bootstrap` — 2/3 FAIL -> PASS (2 passed, 3 skipped)

Two stacked causes, and the standing "model sensitivity under glm-5.3"
hypothesis was **wrong**.

### Cause 25 (PRODUCT, `9cbed71`) — bootstrap silently reported success

Live capture from the Job:
```
[bootstrap] ask_admin: Please provide your Telegram bot token ...
[bootstrap] admin replied: test-token:FAKE_KUBECLAW_E2E
Max tool rounds (20) reached in bootstrap, aborting
```
`MAX_TOOL_ROUNDS` was hardcoded at 20 and the telegram skill (npm ci, write
channel-entry.js, validate it, ask, validate token, hash, commit) needs more
than http/irc — which is why only telegram failed.

Worse, `main()` called `process.exit(0)` unconditionally, so the Job reported
**Complete** after aborting. `INFRA_LOG.md` had already recorded this as
known-unfixed. It is the failed-measurement rule again: a failure reporting
success. Now exits 1, and the cap is overridable
(`KUBECLAW_MAX_TOOL_ROUNDS` env / `maxToolRounds` chart value, default 20).

### Cause 26 (TEST PREMISE) — a fake token can never complete this bootstrap

With 40 rounds the agent got past the cap and reached validation, which
correctly rejected the fake token:
```
ask_admin: The token ... appears invalid — getMe returned
           {"ok":false,"error_code":404,"description":"Not Found"}
```
`bootstrap-telegram.md` Step 3 says "do not proceed until validation succeeds",
so `commit_channel_config` is unreachable without a real BotFather token. **The
product is correct; the test's premise was wrong.**

AC1b now asserts the dialogue machinery that IS verifiable with a fake token —
question asked, reply delivered, live validation performed, invalid token
refused — plus a negative assertion that a fake token must NOT commit (which
would mean the validation gate was bypassed). AC3/AC4 are `skipIf(!REAL_BOT_TOKEN)`,
matching the existing whatsapp/imessage precedent. AC1b went 295s-timeout ->
56s-pass.

### Note on the reviewer subagent

Its root cause (an `ask_admin` deadlock) was **wrong for the failure that was
firing** — the capture showed exactly ONE `ask_admin` and ONE `admin replied`,
and zero Telegram API calls. But it was right about the *next* bug in the
stack: once the round cap was lifted, the second `ask_admin` appeared exactly
as it predicted. It also flagged that part of its own reasoning was inferred
rather than observed, which is why I captured instead of acting on it.

## Scorecard (cumulative this session)

| file | before | after |
|---|---|---|
| `capabilities` | 10/1/0 | **11/0/0** (twice) |
| `rag` | 0/0/3 beforeAll fail | **3/3/0** |
| `transcription` | 0/0/4 beforeAll fail | **4/4/0** |
| `orchestrator-restart` | 4/1/0 | **5/5/0** (cause unattributed) |
| `channel-telegram-bootstrap` | 2/3/0 | **PASS 2 passed / 3 skipped** |

Product defects fixed: 22, 23, 24, 25.

---

# 2026-09-01 — `multi-user` 0/0/5 -> **PASS 4 passed / 1 skipped**

The one skip is the deliberate `it.skip` (capability ACL, covered by
`capabilities` #6/#8). Run: 155s.

**Prior all-skip cause (reviewer, evidence-based):** `getChannelPodName()`
selected `app=kubeclaw-channel-http`, a Deployment that never exists, and threw
out of `beforeAll` — fixed in `eff9f53` (2026-08-31). This run's log confirms the
real name (`svc/kubeclaw-channel-e2e-http`).

**Reviewer verdict on the task-isolation test was WRONG, and worth recording
why.** It called the 416 ms pass vacuous, reasoning that the success path must
block >= 5 s because "the orchestrator does NOT write to resultStream on
success". That claim came from a comment *in the test file itself* — and the
comment is false: the `schedule_task` branch in `src/k8s/ipc-redis.ts` writes a
`Scheduled task ...` result on success. Reproduced the exact probe against the
live cluster: `list_tasks` answered in **5 ms**. The early-return path would
take ~1 ms, not 416 ms; 416 ms is one `kubectl logs` round-trip, i.e. the full
path ran. Same trap as `export.test.ts`: an in-file comment stated as fact,
believed by the next reader. Corrected the comment in both `multi-user` and
`tasks` (which carried the identical wrong claim).

Reviewer's second flag stands and is worth a look later: in-test
`console.warn` output does not appear in the verbose log (globalSetup output
does), so "no warning in the log" is not evidence of anything in this suite.

---

# `channel-upgrade` — re-opened with capture; the "coupling" was five specific faults

Previous session stopped this file as "tests share mutable state, needs a
design call". Ran it once more with a 10 s state snapshot loop + orchestrator
log follow (`/tmp/kc-capture-upgrade.sh`). Result before any change:
**5 passed / 1 failed + afterAll hook timeout**, and three of the five passes
were vacuous. Every fault below is confirmed by the capture, not inferred.

## Harness faults (test file)

| # | fault | evidence |
|---|---|---|
| H1 | `deleteIssued()` and the grace-period probe ran `kubectl get` with **no `-n`**; kubectl context ns is `default` -> 404 -> "deleted" for every name | grace-period test passed in **212 ms** against a 300 s grace. Three assertions vacuous (grace, v3-deleted, Job-cleaned-up). The earlier "cause 20" fix passed for the wrong reason. |
| H2 | concurrent test asserted exactly ONE PVC labelled `kubeclaw.io/runtime=true` | every runUpgrade-created PVC carries that label, including the one the Deployment mounts; the count is >= 2 after any successful upgrade, by construction |
| H3 | `mutateRuntimePackageJson` picked `items[0]` by `job-name` label | orphaned Succeeded pod from the prior Job of the same fixed name was still listed (see P3) |
| H4 | afterAll: eight `kubectl delete` calls each block on a finalizer up to 10 s | `Hook timed out in 60000ms` |
| H5 | concurrent test `kubectl delete job` under the orchestrator, then expected a new upgrade | that is exactly what trips P1 |

## Product faults (confirmed live)

| # | fault | capture |
|---|---|---|
| P1 | `<instance>:upgrade` lock never released when the Job fails (non-deadline) or disappears. `waitForJobCompletion` RETURNS on NotFound, and `waitForBootstrapJobCompletion` only cleans up on DeadlineExceeded. | `Job not found, may have been cleaned up` -> `bootstrap Job completed successfully` -> next call: `runUpgrade: upgrade already in progress` -> 0 Jobs, test 6 fails. With cause 25 now making an aborted agent exit 1, this also bites a plain failed bootstrap. A unit test *asserted* this behaviour ("instance is NOT freed ... on non-deadline error") — inverted. |
| P2 | `runUpgrade` reused an existing versioned PVC without checking `deletionTimestamp` | retry after MANIFEST_DIVERGENCE: `new runtime PVC already exists, reusing` on a Terminating v3 -> Job pod `xm69q` **Pending for the remaining 10 min** and, being scheduled, it held the pvc-protection finalizer: deadlock. |
| P3 | API `deleteNamespacedJob` without `propagationPolicy` **orphans the pod** (API default is Orphan; kubectl's is Background) | divergence-rejected Job's pod `s7lwd` listed Succeeded for 11 snapshots after the Job was gone |
| P4 | fixed upgrade Job name: a second upgrade of the same channel 409s against the first one's completed Job until TTL | the test worked around it with a manual `kubectl delete job` — a real admin has no such step |

Fixes: P1 — release both lock keys whenever the watcher exits without a commit
(no-op on the success path, where the commit handler already released), record
terminal `error`. P2 — wait (bounded 60 s) for a Terminating PVC to clear, then
create; throw if it does not. P3 — `propagationPolicy: 'Background'` on all four
orchestrator-side Job deletes. P4 — `runUpgrade` reaps a FINISHED prior Job of
the same name (Background) and fails closed on an active one. Unit: +7 tests,
`bootstrap-runner.test.ts` 120/120, integration 28/28.

Harness: `-n NAMESPACE` on both probes (H1); `liveResource()` (exists AND not
Terminating) for the retry assertion; test 6 now COMPLETES the retry upgrade
through the admin dialogue (v3 committed) and races v3 -> v4, asserting v4
exists, v5 does not, one Job (H2, H5); Running-only pod selection (H3);
`--wait=false` + 120 s afterAll (H4). Chart gains `upgradeOldPvcGraceSeconds`
(env `UPGRADE_OLD_PVC_GRACE_SECONDS`), set to 30 in minikube-live-setup so the
grace test measures a real deletion in ~30 s instead of 300.

Note on the earlier stop decision: it was right to stop patching, but the
diagnosis ("coupling, needs isolation") was wrong. With the probes actually
measuring, the ordering contract holds; nothing needed a fresh instance per
test. What it needed was one capture.

The 300 s grace deletion itself works: the capture shows the base PVC go
Terminating exactly at the 5-minute mark.

## Runs 2-3 after the fixes: the probes now measure, and measured a new fault

Run 2 (all fixes above): **4 passed / 2 failed**. The three vacuous passes
became real; P1-P4 fixes verified live (`reaping finished prior upgrade Job`
appears before the v3->v4 create; no `already in progress`; no orphaned pod).
New failures: MANIFEST_DIVERGENCE test -- "v3 should have been deleted" -- and
its downstream retry test. Orchestrator: `independently computed PVC hash`
with **expectedHash === actualHash**, then `channel upgraded successfully`.
The mutation never reached the hash.

Run 3 (partial, with per-pod log follow + a 10 s `cat package.json` through
the inspector): reproduced. Snapshots of the v3 pod's package.json show NO
`description` field at any point through the commit. The pod log has the
answer, verbatim from the agent:

> Upgrade mode: existing credential `PORT=18785` was already set in the
> environment, so no admin question was needed

**Cause 27 (TEST PREMISE):** an upgrade Job gets the instance's credentials
Secret via `envFrom` (Story 181 AC4). The agent sees PORT, skips `ask_admin`,
hashes and commits within ~10 s of container start. The test waited on
`/port/i` (which matched that very chatter) and mutated afterwards -- after
the hash. Run 1 diverged only because that run's LLM chose to ask anyway.
There is no admin-controlled pause on an upgrade to hide a mutation behind.

Fix: mutate the instant the `bootstrap` container reports Running (staging is
a regular init container, already complete; the agent needs several LLM
turns before its hash step), and a `driveUpgrade()` helper that lets every
upgrade run to its outcome, answering the port question only if the agent
asks. Applied to the happy-path patch test, the divergence test and the
concurrent test's completion step.

**Reviewer note.** The reviewer (working from the diff, not the logs -- I had
deleted the run-2 capture when relaunching) ranked "stale reaped pod still
Running, `items[0]` picked the wrong one" first. The run-3 capture refutes it:
the prior pod was Succeeded before the new one existed, and only one pod ever
carried the label. Its answer on `kubectl logs job/<name>` defaulting was
correct and useful. Same lesson as always: the reviewer flagged its ranking as
inferred, and one direct observation (package.json through the inspector, on
a timer) beat the whole ranked list. Keep capture dirs per run.

## Runs 4-5: the upgrade agent can also REPAIR the divergence

Run 4 (mutate on bootstrap-container-start): 4/2. The new container probe never
fired -- not a probe bug (verified the jsonpath on a live pod) but a
sequencing one: every `postChatAndCollectReply` in that run hit its full
60 s without seeing an assistant SSE event, so the probe started after the
pod's 45 s Running window had closed. The agent committed **7 s** after
container start. Fix: those chats are fire-and-forget (everything asserted is
cluster state), and the probe watches the inspector sidecar, which is up a
beat before the agent container.

Run 5 (mutate on inspector-start): 3/3, and the capture is conclusive. The
inspector snapshots show the `description` field PRESENT at 18:53:00 and
18:53:11, GONE at 18:53:23, commit at 18:53:35 over the pristine file. The
agent's own log:

> The runtime package files on the PVC have diverged from the channel
> manifest -- there's an extraneous `description` ... I'll reconcile the
> runtime ... The runtime PVC now matches the canonical manifest.

**Cause 28 (TEST PREMISE, final form).** Across five runs the upgrade agent
did three different things with a PVC mutation: committed before it landed
(runs 2-4), asked the port question and committed blind (run 1 -- the only
"pass"), and inspected, repaired and committed a matching hash (run 5). None
of these is a defect; the orchestrator's independent recompute is *designed*
to be agent-proof. But it means the PVC-side lever is not a test lever at all
against a live LLM. The grace-period test, by contrast, now takes a real 29 s.

Fix: induce the divergence on the REGISTRY side. The commit check reads
`manifestHash` from the kubeclaw-channel-manifests ConfigMap at commit time
(`getManifestHash`), and the reconciler rewrites that ConfigMap only at
startup and on `register_channel_manifest` (verified). The test patches the
entry's `manifestHash` to `f*64` before calling upgrade_channel and restores
it in `finally`. Whatever the agent commits, the orchestrator must reject --
same rollback branch, deterministic, no dependence on LLM behaviour.

Harness note: chaining the run launch inside the background waiter meant the
waiter's 10-min kill took the run with it. Launch in its own call.

## Run 7: `channel-upgrade` **6 / 6 PASS** (EXIT 0) — for the right reasons

Orchestrator capture, in order: v1->v2 commit; `reaping finished prior
upgrade Job` (P4); `MANIFEST_DIVERGENCE — hard-rejecting commit` on the
registry-tampered v2->v3 (cause 28 lever); retry v2->v3 `upgraded
successfully` (P1/P2: lock free, fresh PVC); reap again before the concurrent
v3->v4. Grace test 33 s (real). Divergence test 46 s. No `already in
progress`, no orphaned pods.

Run 6 (thrown away -- my `readManifestEntry` jsonpath lost a backslash
through the Python heredoc; the reviewer caught it before the run finished)
also produced a genuinely new one-off: the admin LLM **mistyped one hex
character** relaying the 64-char target hash into `upgrade_channel`. The value
is advisory (the commit check reads the registry), so the env assertion now
checks shape, not the LLM's transcription.

Reliability: re-running (rule: 3x after a fix). Unit suite 3863/3863.

**Run 7 reviewer (independent, from the capture):** all six GENUINE, each
transition cross-confirmed in orchestrator.log and state.log (divergence:
expected `ffff…` vs actual `0032fa74…` at 19:20:02.469, v3 deletionTimestamp
the same second; restore confirmed by the retry's matching hashes). Two
fragilities flagged and closed: the Terminating-PVC wait had ~25 s margin
against a 60 s bound (now 120 s), and `driveUpgrade` answered a post-rejection
"what next?" question with a port (now only answers questions mentioning
"port"). Coverage note, unchanged: under real LLM latency the second racer is
rejected by the admin HTTP single-flight guard, not by runUpgrade's own
ALREADY_IN_PROGRESS branch -- which the file header already says.

## Run 8: `channel-upgrade` **6 / 6 PASS** again (EXIT 0)

Same transitions in the same order. `waiting for Terminating PVC to clear`
logged 18 times at 2 s = ~36 s, exactly the margin the reviewer flagged; the
bound is now 120 s. Run 9 is the third repeat and the first with that bound
and the port-only `driveUpgrade` answer.

## Run 9: `channel-upgrade` **6 / 6 PASS** (EXIT 0) — three in a row

Runs 7, 8, 9 all green with the same orchestrator transitions (divergence
hard-reject, retry commit, reap before the race). Run 9 was the first with the
120 s Terminating-PVC bound and the port-only `driveUpgrade` answer.

| test | run 7 | run 8 | run 9 |
|---|---|---|---|
| creates PVC + Job + env | 3.6 s | 3.9 s | 3.8 s |
| Deployment patched | 26 s | 29 s | 24 s |
| old PVC deleted after grace | 33 s | 29 s | 29 s |
| MANIFEST_DIVERGENCE rollback | 46 s | 38 s | 42 s |
| retry allowed | 38 s | 39 s | 36 s |
| concurrent | 70 s | 71 s | 71 s |

`channel-upgrade`: 3/3 "coupled, stopped" -> **6/6 x3**. Closing it.

Next: `bootstrap-skill-registry`, `bootstrap-status`, `bootstrap-audit`,
`channel-manifest-registry` -- all have fix commits on this branch (08-27,
08-31) but no verified result in this record. Running as one batch.

---

# Batch: `bootstrap-skill-registry`, `bootstrap-status`, `bootstrap-audit`, `channel-manifest-registry` — 26 passed / 13 failed

One cause under 11 of the 13.

## Cause 29 (HARNESS design + PRODUCT durability): a second process cannot act on an in-memory database

The decisive line, from `channel-manifest-registry` AC2:

```
executeTool(register_channel_manifest) failed:
stderr: Error: database disk image is malformed
```

Seven live files call admin tools by `kubectl exec` into the orchestrator pod
and running `node -e "import('/app/dist/admin-shell.js').then(m => m.executeTool(...))"`.
But `src/db.ts` is **sql.js: the whole database lives in memory** and
`saveDatabase()` persists it by exporting the entire image over the file.
So the exec'd process loads its OWN copy from disk, registers the skill or
manifest into that copy, saves -- and the orchestrator's next save (any
mutation, or its periodic one) overwrites the file with an image that never
had the row. Every "registered X is absent from list", "identical re-register
bumped the ConfigMap", "remove returned already absent" is this. The 08-31
commit `8a7039a` ("persist admin registry writes") added `saveDatabase()` to
the register handlers, which made the exec'd process's write reach the file
-- and made the race visible instead of fixing it. Whether these tests passed
depended on which process saved last.

`malformed` is the same race seen from the other side: `saveDatabase` was an
in-place `writeFileSync` (truncate + write), and the exec'd process read the
file mid-overwrite.

Fixes:
- PRODUCT: `saveDatabase` writes `<db>.tmp` then renames -- a reader or a
  crash never sees a partial image. Unit test added.
- PRODUCT: `POST /tools {name, input}` on the admin HTTP server -- same Basic
  auth as `/chat`, runs `executeTool` in the orchestrator process with the
  authenticated username as the audit identity, returns the tool's string.
  The admin could already invoke any tool through the LLM; this is the same
  capability without the LLM. `toolsRoute` unit-tested (400s, dispatch).
- HARNESS: `e2e/lib/admin-tool-http.ts` (`runAdminToolHttp`, synchronous via
  curl so the six files' synchronous call sites are untouched). Each file's
  `runAdminTool` now delegates to it. `bootstrap-audit` AC4's
  "admin_identity reflects the authenticated username" becomes a real
  assertion instead of a value the test handed in.

Not this cause (separate, still open): `bootstrap-status` AC2 "recent[] entry
persists after orchestrator pod restart" (timed out waiting for the Job's
Failed condition, 303 s) and AC5; two `Hook timed out in 30000ms` afterAlls in
`bootstrap-audit` and `bootstrap-status`.

## Batch run 2 (on `POST /tools` + atomic save): 13 failed -> **8 failed / 31 passed**

Every cause-29 failure cleared, and the audit/registry tool calls went from
~25 s each (kubectl exec + cold node import) to **~50 ms**. The 8 that
remained, with the batch reviewer's attribution (all confirmed in code):

| # | failure | cause | fix |
|---|---|---|---|
| 30 | `bootstrap-audit` AC2/AC4: `skill_content_hash` length 0 | PRODUCT: `handleBootstrapChannelFromSkill` passed `skillContentHash: ''` / `manifestHashRequested: ''` with a "follow-on story" placeholder comment (admin-shell.ts:1373) | `lookupBootstrapAuditHashes()` — override registry first, Helm baseline second, never throws; unit-tested |
| 31 | `bootstrap-skill-registry` AC3(e): `expectedQuestions: []` accepted | PRODUCT parser (`skill-format.ts`): inline `[]` pushed as one question named `"[]"`, so the required-non-empty check was unreachable for exactly the input it exists for | parse inline arrays; `[]` is empty; unit-tested. AC4 cascaded from this (a mutated skill made the "identical" re-register a real change) |
| 32 | `bootstrap-skill-registry` AC5 and `channel-manifest-registry` AC5: ConfigMap reads returned '' | HARNESS: `jsonpath={.data.bootstrap-http-echo}` / `{.data.telegram}` — the keys are `bootstrap-http-echo.md` / `telegram.json`; an unescaped dot is a path separator | `\\.md` / `\\.json` (same slip I made in channel-upgrade an hour earlier) |
| 33 | `bootstrap-status` AC2: waited 5 min for the Job's Failed condition; AC5 cascaded | HARNESS: the test's comment claims "the helm setup sets BOOTSTRAP_SKILL_TIMEOUT_SECONDS=60"; nothing does — the deployed deadline is 900 s. Structurally could never pass | AC1 starts the bootstrap through `/tools` with `timeout_seconds: 60` |
| 34 | `bootstrap-status` AC3: `no assistant reply received on /events` (30 s) | HARNESS: two LLM chat round-trips whose only purpose was to reach in-process state; the exec transport could not | both reads via `/tools` |
| 35 | `bootstrap-audit`/`bootstrap-status` afterAll `Hook timed out in 30000ms` | HARNESS: two sequential `kubectl delete` calls, each allowed 30 s, inside a 30 s hook | `--wait=false`, 120 s hook |

Batch run 3 follows with all of the above.

## Batch run 3: **37 passed / 2 failed** (from 26/13 two runs ago). Unit 3874/3874.

Causes 30-32 and 34-35 confirmed cleared. Remaining: `bootstrap-status` AC2
(+ AC5 which reads AC2's row). With the 60 s deadline now honoured, AC2 still
waited 303 s for the Job's `Failed` condition. Reading the product path: the
orchestrator's `waitForBootstrapJobCompletion` reacts to DeadlineExceeded by
calling `cleanupBootstrapResources`, which writes the history row AND deletes
the Job -- so the test's 5 s poll on the Job condition was racing a window of a
few seconds and losing (**cause 36**, harness). AC2 now polls the thing it is
actually about -- `bootstrap_status` recent[] through `/tools` -- until the
terminal row appears, then restarts the orchestrator. Batch run 4 running.

**Run 3 reviewer:** all 37 passes genuine (cited assertions + log lines);
cause-36 diagnosis confirmed by tracing `cleanupBootstrapResources` (Job
delete is step (a), history row is step (d.5)); the row IS written on the
`/tools` path (`registerBootstrapMeta` is unconditional, and the watcher shares
the process). Expected time-to-terminal for a 60 s deadline: 65-75 s against
the new 4-min wait. Two notes, not acted on: `channel-manifest-registry` AC5
permanently converts the namespace's `telegram` manifest to admin-registered
(no remove tool exists; harmless because every run is a fresh namespace), and
`bootstrap-status` "limit caps recent[]" would pass vacuously on a near-empty
table.

## Batch run 4: 37 / 2 again — and the last two could never have passed

With the cause-36 wait in place, AC2 still saw no terminal row in 4 min. The
capture shows the product doing its job: `elapsed-time fallback detected
DeadlineExceeded` at +65 s, cleanup, `instance freed`. No "failed to record
terminal" warning either. So the row was written -- and the test could not
see it.

**Cause 37 (HARNESS):** `bootstrap_status` returns `active[]` in camelCase
(`instanceName`) but `recent[]` as raw `bootstrap_history` rows in snake_case
(`instance_name`). AC2 and AC5 searched `recent` by `e.instanceName` --
`undefined` on every run, before and after every other fix. Fixed the three
finds. The camel/snake split in one tool's output is a product wart worth a
follow-up, but not a defect the test was written against.

Running `bootstrap-status` alone; the other three batch files have now passed
identically in runs 3 and 4.

## `bootstrap-status` alone: 4/2 -> **6 / 6 PASS**

Solo run 1 got past the terminal-row wait (105 s, i.e. the 60 s deadline plus
the watcher) and failed one step later, with the real error finally visible:

```
curl: (7) Failed to connect to 127.0.0.1 port 14083
curl: (52) Empty reply from server
```

**Cause 38 (HARNESS):** AC2 rollout-restarts the orchestrator; the admin
port-forward dies with the old pod. The old kubectl-exec transport never
touched the port-forward, so this only surfaced once tool calls went over
HTTP. The setup's supervisor re-establishes the forward within seconds, so
`runAdminToolHttp` now retries curl connection failures (7/52/56) for up to
60 s. Solo run 2: 6/6, AC2 105 s.

`bootstrap-status`: 4 causes on one file (33 deadline assumption, 34 chat
round-trips, 36 Job-condition race, 37 snake_case rows, 38 port-forward) --
plus cause 29 underneath all of them. Each one only became visible when the
one in front of it was removed.

Batch run 5 next: all four files in one invocation.

## Batch run 5 (all four files): **38 / 39** — one new race, product-side

`channel-manifest-registry` AC5 read the ConfigMap right after
`register_channel_manifest` returned and found the *baseline* telegram
manifest, while `list_channel_manifests` already showed the override. Passed
in runs 3 and 4 by timing.

**Cause 39 (PRODUCT):** both registries fired the ConfigMap reconcile as
`reconcile?.().catch(log)` and returned immediately, so the tool reported
success before the ConfigMap reflected the write. A bootstrap started right
after a register would stage the OLD manifest (`stage-runtime` reads the
ConfigMap). Fix: the registries return the reconcile promise (`reconciled`)
and the register/remove handlers await it before answering. Regression test
pins that the promise settles only after the reconcile runs. No e2e change.

Reviewer of the passing `bootstrap-status` run: AC2 genuine -- the history
write's `saveDatabase()` is synchronous and the store snapshot shows
`messages.db` rewritten in the same 10 s window as the cleanup, ~40 s before
the old pod got SIGTERM; the post-restart read was answered by the new pod.
AC5 is, as its own comment says, "AC2's row is still there 65 ms later".

## Batch run 6: **39 / 39 PASS** (EXIT 0). Unit 3875/3875.

`bootstrap-skill-registry`, `bootstrap-status`, `bootstrap-audit`,
`channel-manifest-registry`: 26/13 -> 39/39 across six runs, eleven causes
(29-39). Run 7 is the repeat.

**Run 6 reviewer:** cause-39 mechanism confirmed from the diff; the awaited
reconcile is visible as +120..+310 ms on the register/remove tests. No
orchestrator capture existed for run 6 (my capture loop had died and I did not
check) -- restarted for run 7. Two latent notes, recorded not acted on:
`channel-manifest-registry` AC5 overrides the shared `telegram` manifest with no
restore (fresh namespace per run, and the two later files that bootstrap
telegram passed after it in run 6, so latent), and the two "GC disabled" e2e
tests only show a fresh row was not pruned within seconds.

## Batch run 7: **39 / 39 PASS** again (EXIT 0) — two in a row. Closing the batch.

Next: `channel-declarative-install-remove` and `channel-sidecar` -- both
rewritten onto `/tools` today, both last "passed" through the exec transport
by timing (they were 3/0 when the clobber race happened to fall their way).

## `channel-declarative-install-remove` + `channel-sidecar` on `/tools`: **6 / 6 PASS**

Both files verified on the in-process transport (their earlier 3/0 results
had been through the exec race).

## Session scorecard (2026-09-01/02)

| file | before | now |
|---|---|---|
| `multi-user` | 0/0/5 | 4 passed / 1 intentional skip |
| `channel-upgrade` | 3/3, "coupled, stopped" | 6/6 x3 |
| `bootstrap-skill-registry` | 10/4 | 15/15 x2 |
| `bootstrap-status` | 4/2 | 6/6 x3 |
| `bootstrap-audit` | 8/3 | 11/11 x2 |
| `channel-manifest-registry` | 5/3 | 7/7 x2 |
| `channel-declarative-install-remove`, `channel-sidecar` | 3/0 by luck | 3/3 each on /tools |

Product defects fixed this session: 25 (bootstrap abort exit 0), P1-P4
(upgrade lock / Terminating PVC / Job reap / orphaned pods), 29 (atomic DB
save + in-process tool route), 30 (audit hashes), 31 (`expectedQuestions: []`),
39 (reconcile awaited). Unit/integration: 3875 / 3875.

Next: the whole minikube-live suite in one invocation (51 files).

**Reviewer (declarative + sidecar):** all six genuine; every probe is
namespace-scoped and absence is read from `--ignore-not-found` + empty stdout.
Confirmed the exec transport endangered even K8s-only tools: `executeTool`
always runs `initDatabase()`, which ends in `saveDatabase()` -- so a second
process saved ITS image over the orchestrator's on every call, whatever the
tool touched. The `/tools` rewrite is a real fix for these two files too.

---

# Full minikube-live suite, one invocation (2026-09-02 01:17-02:21, 64 min)

**Test Files 42 passed / 4 failed / 6 skipped (52). Tests 220 passed / 4 failed /
34 skipped / 13 todo (271).** Previous full-suite baseline (2026-08-30):
835 pass / 34 fail / 267 skip -- different reporter and file set, but the
failure count went 34 -> 4.

| file | failure | first read |
|---|---|---|
| `agent-catalog` Stage 3 (+4 cascade) | `bash_persist` write: `sh: can't create kubeclaw-persist-x.txt: Permission denied` | host path shows the per-group subdir `http-http-alice` is `root:root 0755` (kubelet creates missing subPath dirs as root) while the tool pod runs as uid 65534 (hardened since 8d2ba00). PRODUCT: `bash_persist` cannot write the group PVC. |
| `channel-telegram-bootstrap` AC1b | "a fake token reached commit_channel_config" | orchestrator capture has NO telegram commit; the test's "committed" branch also matched a finished Job or a log line mentioning the tool name. HARNESS: classifier now requires the channel Deployment. |
| `web-search` | no sidecar pod in 90 s | orchestrator spawned web_fetch/bash/bash/places_search in that window and never a web_search: the request never reached it. LLM did not call the tool, or the channel did not forward -- needs the channel pod log (not captured). |

**Cause 40 (PRODUCT, `c7e7f45`):** a writable `mount: group` tool pod gets a
root `group-dir-init` container that chowns `/work` to the tool's uid/gid
before the tool starts. Running `agent-catalog` alone on the new image.

`agent-catalog` alone on the cause-40 image: **4 / 4 PASS** (Stage 3 write 27 s,
Stage 4 read-back 2 s).

**Full-run reviewer:** cause 40 confirmed (uid 65534 since 8d2ba00; the two
08-30/31 passes ran against an already-owned directory, most likely from
before a minikube reset, not vacuously). web-search: the browser file spawned
a real `web_search` sidecar in the SAME run and a solo retry of web-search
passed -- the LLM simply did not call the tool that time. Its telegram
theory (leaked Deployment) assumed the other suite's never-run teardown; this
suite recreates the namespace every run, and the run used the OLD classifier.
New find: `bootstrap-hash-mismatch` threw `POST /chat returned 429` in
beforeAll (admin single-flight guard, previous file's turn still running) and
vitest filed its five tests as *skipped* -- cause 41. The SkipReporter summary
also never printed (the whatsapp-bootstrap worker failed to terminate).

**Cause 41 (HARNESS):** the admin server's single-flight guard answers 429
while a previous chat turn is still running; nine files' copied
`postChatAndCollectReply` threw on it, and in `bootstrap-hash-mismatch` that
happened in beforeAll -- five tests filed as *skipped*. Shared
`e2e/lib/admin-chat.ts` (`postChat429Retry`, waits up to 120 s) now backs all
of them (`bootstrap-timeout` and `bootstrap-status` already retried).

**Cause 42 (LLM choice):** `web-search` depends on the live model calling the
tool on the first ask. Up to three directive turns; the product path is
exercised the moment it does.

## Verification batch (hash-mismatch + telegram + web-search): **8 passed / 3 skipped**

`bootstrap-hash-mismatch` 5/5 (was 0 run / 5 "skipped" via the beforeAll 429),
`channel-telegram-bootstrap` 2 passed + 3 token-gated skips (new
Deployment-based classifier), `web-search` 1/1. First launch of this batch
died in globalSetup ("bootstrap Job kubeclaw-bootstrap-e2e-http did not appear
within 90000ms" -- the setup drives that bootstrap through the admin LLM);
relaunch went straight through. Left as an observation: the harness's own
setup has an LLM in its critical path.

Next: full suite, second run.

**Verification-batch reviewer:** all eight genuine, each tied to an
orchestrator-log event (hash-mismatch: divergence line, distinct retry
bootstrapJobId, TOCTOU advisory-vs-actual; telegram: two `bootstrap admin
question recorded` lines, no commit for the instance; web-search: exactly one
`web_search` sidecar spawn, attempt 1). Two notes: `waitForToolPod` in
web-search can be satisfied by another file's concurrent web_search pod in a
full-suite run (label + timestamp window only), and in hash-mismatch an
orphaned retry Job later received a legitimate commit through the shared admin
conversation -- latent, scoped-out of the assertions. Acted on its setup
finding (**cause 43**): globalSetup now triggers the http bootstrap via
`POST /tools` instead of asking the admin LLM and racing a 90 s Job wait.

## Full run 2 (in progress, 25/51 files at the hour): three failures, two causes, both mine to fix

`bootstrap-timeout` "Job did not appear within 60s": the live orchestrator log
shows the Job created 62 s after the post -- a slow admin LLM turn, and the
test's trigger was the LLM (**cause 45**, harness: now `POST /tools`, like
setup). `channel-telegram-bootstrap` AC1 "The operation was aborted due to
timeout": `postChat429Retry` reused the caller's `init`, whose
`AbortSignal.timeout(10_000)` was created once -- after 10 s of 429 waiting
every retry aborted instantly (**cause 44**, my own helper from cause 41). Each
attempt now gets its own signal. AC1b cascaded from AC1.

## Full run 2 (05:28-06:36, 68 min): **226 passed / 4 failed / 28 skipped / 13 todo**

Run 1 -> run 2: passes 220 -> 226, skips 34 -> 28 (hash-mismatch's five now
run and pass), failures 4 -> 4 but a different four: `bootstrap-timeout`
(cause 45), telegram AC1 + AC1b (cause 44, my abort-signal reuse), `web-fetch`
(cause 42's twin -- now also gets three directive turns). Run 1's
`agent-catalog` (cause 40) and `web-search` passed. Run 3 launched with all
of the above plus the deterministic setup trigger (cause 43).

**Run 2 reviewer:** F1-F3 attributions confirmed (Job created 159 ms after the
tool call, so all of the 60 s went to the LLM turn; the abort-signal reuse
verified from the helper's history; zero orchestrator activity during the
web-fetch window). Per-file diff run 1 -> run 2: 3 PASS->FAIL (the three
above), agent-catalog + web-search FAIL->PASS, hash-mismatch + researcher
SKIP->PASS, nothing else moved. Two harness notes acted on / recorded: the
`Promise.race([chatReply, jobAppeared])` pattern in the bootstrap files
rejected as soon as the chat promise rejected, denying the Job wait its
window (now both branches resolve); the SkipReporter summary printed in
neither full run, and the `Failed to terminate forks worker` warning always
names whichever file ran last (generic pool shutdown, not file-specific).

## Full run 3 (in progress): `bootstrap-hash-mismatch` TOCTOU — cause 46

Orchestrator capture: B's Job created 07:01:05, then NO commit of any kind
until the test's cleanup at 07:03:56. Instance A's retry Job (left pending by
the "instance freed" test) was created 60 s earlier and was also awaiting its
port question, so the chat answer "Use port 18782." left the admin LLM two
`reply_to_bootstrap` targets to choose from -- and B never got it. The
verification-batch reviewer had flagged exactly this ambiguity. Fix: the
TOCTOU answer goes through `/tools` `reply_to_bootstrap` with
`instance_name` = B. Also fixed this file's own namespace-less `deleteIssued`
(H1 again).

## Full run 3 (06:38-07:48): **226 passed / 4 failed / 28 skipped / 13 todo**

Same tally as run 2, different four: hash-mismatch TOCTOU (cause 46, fixed
mid-run) and `channel-src-push` AC2 "bootstrap dialogue completes when admin
answers the port question" timing out at 300 s, with AC3/AC5 cascading. That
file passed in runs 1 and 2. Everything fixed in run 2 held: bootstrap-timeout,
telegram AC1/AC1b, web-fetch all green.

**Cause 47 (LLM relay):** `channel-src-push` AC2 -- the orchestrator recorded
two admin questions for the instance 24 s apart and never a commit; the
"Use port" answer relayed through the admin LLM did not reach the agent (no
second bootstrap pending this time). New shared
`answerBootstrapQuestion()`: posts the chat answer, watches the Job log for
`[bootstrap] admin replied:` for 45 s, and otherwise delivers it directly via
`/tools reply_to_bootstrap` to the named instance. Applied to the two
port-answer sites (`bootstrap-channel-http-echo`, `channel-src-push`). Run 4
launched.

## Run 4 (in progress) + run 3 reviewer: two product defects under the "lost reply" failures

**Cause 48 (PRODUCT, agent-runner + orchestrator):** `ask_admin` published its
question and logged it BEFORE `waitForAdminReply` created and subscribed its
Redis client. A reply arriving in that window -- likely when a test or admin
answers the instant the question is visible -- was dropped on pub/sub, and
`reply_to_bootstrap` still answered "Reply forwarded" because it never looked
at the publish receiver count. Fix: the agent now subscribes first and
publishes the question from the subscription callback; the orchestrator
refuses (and keeps the question pending) when `publish` reports zero
subscribers. Unit-tested on the orchestrator side. The run-3 reviewer traced
both lost-reply failures to this shape (inferred: no agent pod log survived).

**Cause 49 (PRODUCT, chart RBAC):** the orchestrator Role granted
`patch`/`replace` but not `update` on networkpolicies, so every per-group
capability reconcile 403'd on `replaceNamespacedNetworkPolicy` and the MCP
pods' schema scrape timed out behind an un-updatable policy (18x
`per-group capability reconcile failed`, 12x `schema_scrape_failed` per run).
Added `update`.

Run 4 TOCTOU: A's retry Job and B's Job were created 3 s apart; B's port
question arrived 2 min later, past the 90 s wait. The "instance freed" test
now deletes A's retry Job once its assertion holds (the orchestrator frees
the instance on NotFound since P1), and B's wait is 150 s.

**Cause 50 (LLM inside the bootstrap agent):** run 4's
`bootstrap-channel-http-echo` Job was created 08:36:58 and the orchestrator
logged `Job completed successfully` 96 s later with no admin question and no
commit -- the agent's own model ended its loop without following Step 1.
AC2/AC3/AC5 cascaded. New `awaitBootstrapQuestion()` polls for the question
and, if the Job finishes first, deletes it and restarts the bootstrap once via
`/tools` (the orchestrator frees the instance on NotFound since P1). Applied
to http-echo and src-push AC2. Sidecar tool Jobs showing `Failed:
DeadlineExceeded` after their result is delivered is by design (self-cleaning
via TTL), not a defect -- every tool test in run 4 passed.

## Full run 4 (07:52-09:03): **226 passed / 4 failed / 28 skipped / 13 todo**

The four: hash-mismatch TOCTOU (cause 46 + the concurrent-pod delay, fixed
before the run ended) and http-echo AC2 + two cascades (cause 50). Everything
fixed in runs 2-3 held: `channel-src-push`, `bootstrap-timeout`, telegram,
web-fetch, web-search all green. Run 5 launched on causes 48-50.

Three full runs in a row at 226 / 4, each time a different four -- the suite
is now failing only on the two live LLMs (admin relay, bootstrap agent) and
the harness gaps they expose, one per run.

## Full run 5 (in progress): two more LLM-choice misses, both now covered

`browser` web_fetch directive: no tool pod (the browser file's three directive
tests had no retry loop; they now get the same three turns as web-fetch and
web-search). `channel-telegram-bootstrap` AC1b (**cause 51**): the bare fake
token posted to `/chat` was never relayed -- zero `reply_to_bootstrap`
refusals logged, no second question, and the Job completed 2.4 min later --
so the token answer now goes through `answerBootstrapQuestion` (relay, then
direct delivery to the instance).

**Run 4 reviewer (corrections + confirmations):** in the TOCTOU failure
NEITHER A's retry nor B ever recorded a question in the ~100 s before the
test's cleanup deleted them; the question I attributed to B belonged to
`e2e-chan-upgrade`. So "two pods staging slowed B" is plausible, not shown.
The fix (delete A's retry once asserted; 150 s wait) stands, its
justification is weaker than written. Cause 50 confirmed cleanly (fresh PVC,
96 s, no question, no commit). The two orchestrator pod changes mid-run are
`orchestrator-restart` and `bootstrap-status` AC2 doing their jobs. Cause 49's
403s still present in run 4 (image predates the chart fix). New observation,
not acted on: `ioredis MaxRetriesPerRequestError` -> "Per-job ACL minting
failed; falling back to shared tool-server Redis user" (4x) -- a silent
isolation downgrade worth its own look.

## Full run 5 (09:05-10:19, 74 min): **228 passed / 2 failed / 28 skipped / 13 todo**

Best tally yet. The two: `browser` web_fetch directive (LLM declined the
tool; that file now retries) and telegram AC1b (cause 51). Cause 49
confirmed closed: zero networkpolicy 403s in the run-5 capture. Everything
from runs 2-4 held, including hash-mismatch TOCTOU (5/5) and http-echo.
Run 6 launched on the browser/telegram changes.

## Full run 6 (in progress): `channel-upgrade` 5 failures on the same image that passed it in run 5

Capture: upgrade Job created 10:33:48, `Job completed successfully` 111 s later,
no commit, no question. **Cause 52** = cause 50 on the upgrade path: the
upgrade agent's model ended its loop without acting. `driveUpgrade()` now
re-runs `upgrade_channel` once via `/tools` when the upgrade Job finishes
without the expected outcome (runUpgrade reaps the finished prior Job). Four
of the five failures cascaded from the first.

**Run 5 reviewer:** reply path after cause 48 -- 11 questions recorded, 0
"no subscriber" refusals, 10 of 11 answered and committed (9-53 s after the
question); the eleventh is the telegram AC1b case (old test code: bare token
to /chat, no relay, Job completed 141 s later -- cause 51). RBAC: zero
networkpolicy 403s; `per-group capability reconcile failed` gone;
`schema_scrape_failed` persists as `waitForReady: timeout after 30000ms` for
the mcp-database/filesystem pods -- a readiness/resource matter now, not
permissions. 21 sidecar tool Jobs, no OOM/timeouts.

Cluster sizing (asked by the user): minikube runs on the docker driver with
4 CPUs / 8 GiB on a 12-core / 61 GiB host, and sits at ~5.8 GiB used mid-run.
Resize to 8 CPUs / 16 GiB at the next run boundary; expect pod start-up
(staging, Chromium, capability readiness) to improve, not the LLM turns or the
designed waits.

## Full run 6 (10:24-11:44, 80 min): **224 passed / 6 failed / 28 skipped / 13 todo**

Five are `channel-upgrade` (cause 52, fixed mid-run). One new: `http-misc`
"http-capability-deploy" -- `Service kubeclaw-cap-test-http-echo not found`
right after installing a runtime http capability (581 ms into the test).
The browser and telegram fixes from run 5 held. Run 6 was the slowest run
(80 min); resizing minikube from 4 CPU / 8 GiB to 8 CPU / 16 GiB at this
boundary before run 7.

## Cluster incident (11:48-11:55) and sizing

Attempted the resize with `minikube stop && minikube start --cpus 8 --memory
16384`. Two things I should have known: the docker driver ignores new
CPU/memory on an existing profile (delete + recreate is the only way), and a
plain `minikube start` comes up WITHOUT the suite's required Cilium CNI, so
the next globalSetup's `ensureMinikube` deleted and recreated the cluster on
its own -- at its hardcoded 4 CPU / 8192 MiB. The `kubeclaw` namespace's
long-running deployment (orchestrator, redis, broker; ~3d20h old) was lost
with it. Stopped that recreate mid-start; `ensureMinikube` now reads
`KUBECLAW_LIVE_MINIKUBE_CPUS` / `KUBECLAW_LIVE_MINIKUBE_MEMORY` (defaults
unchanged), and run 7 recreates at 8 / 16384. Lesson recorded: only touch the
cluster through the setup script.

Open from run 6: `http-misc` -- the capability was removed via the
task-requests stream 6.6 s after install by something other than this file
(its afterAll runs later; no other file names `test-http-echo`). The
channel pod's LLM has a `remove_capability` tool (direct-llm-runner.ts) --
a candidate source; the stream handler's log now needs the requesting group
to tell. Watching run 7.

**Run 6 reviewer:** cause 52 confirmed (same file, same image passed in run 5;
no Job/pod-level failure signal). http-misc: this file's own afterAll is
ruled out by arithmetic (the second test alone takes 5.4 s; the removal came
5.7 s after install), the per-group reconciler is apply-only, so the ranked
source is a still-running channel-pod LLM turn from an earlier file calling
`remove_mcp_server` on a capability it had just listed. The stream handler's
log now carries `groupFolder`, which settles it on the next occurrence. Run 6
was slower because two live-LLM tests (hash-mismatch TOCTOU 35 s -> 184 s,
web-search 33 s -> 120 s) waited on the provider, not because of the cluster.

## Full run 7 (11:59-13:38, incl. cluster recreate + image builds): **224 passed / 0 failed / 34 skipped / 13 todo**

First full run with no failing test, on the recreated 8 CPU / 16 GiB
cluster with every fix through cause 52. Tests phase 4128 s (~69 min), in
line with run 5's 74 min -- the resize did not make the LLM-bound suite
faster, as predicted. Skips rose 28 -> 34 and the process exited 1: a suite
threw in beforeAll and vitest filed its tests as skipped (cause 41's shape) --
identifying it below. Run 8 launched on the same cluster with the
groupFolder-on-removal log.

**Run 7 reviewer:** skips +6 = transcription's 4 (cold Whisper pull) plus
`bash-data-pvc`'s 2 -- **cause 53**: that file's namespace defaulted to
`kubeclaw`, the machine's personal deployment, so its beforeAll guard passed
only while that happened to exist and skipped silently (no "Failed Suites")
once the cluster was recreated. Now `kubeclaw-live`. Passed delta 228 -> 224 is
those 6 out and run 5's 2 failures back in. Retry helpers: only the two
web_fetch directives needed a second turn; everything else passed on the
primary path. Resize: no measurable effect on pod-start-bound tests (cold
pulls and LLM turns dominate). **Cause 54** (logging): the bootstrap cleanup
deps recognised only `response.statusCode === 404`, so the client's
`code: 404` ApiException was logged as "failed to delete ... (non-NotFound)";
all eight sites now use the shared `isNotFound`.

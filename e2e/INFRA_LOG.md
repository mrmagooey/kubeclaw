# E2E Test Infrastructure — Engineering Log

Running log of work on making the e2e suite **reliably runnable and repeatable**.
Read this before touching `e2e/setup.ts`, `e2e/global-setup.ts`, `e2e/lib/*`, or
`vitest.e2e.config.ts`. It exists mainly to stop the next person repeating
mistakes that already cost hours — the **Mistakes** section is the important part.

Last updated: 2026-08-27.

---

## 1. The core problem

The suite did not produce the same result twice. Two full runs at the same
commit, same cluster:

| Run | Failed | Passed | Skipped |
|-----|--------|--------|---------|
| A   | 26     | 839    | 296     |
| B   | 17     | 843    | 292     |

The failure *sets* were almost disjoint — only one file appeared in both. A
suite in that state cannot be used to judge whether a change is good, which
makes every downstream "is this fixed?" question unanswerable.

---

## 2. Root causes found (in order of discovery)

### 2.1 Parallel execution is unsafe — **serial is mandatory**
`vitest.e2e.config.ts` had `fileParallelism: process.env.CI !== 'true'` —
serial in CI, **parallel locally**. Parallel is not merely racy, it is broken:

`e2e/state-persistence.test.ts` deliberately runs `kubectl delete pod
kubeclaw-redis-0` and waits up to 120s for the replacement. Under parallelism
every other fork holding a Redis connection is reset at once. Measured result of
one parallel run **with all other known races already fixed**:

```
Test Files  101 failed | 1 passed | 41 skipped (143)
Tests         3 failed | 59 passed | 1096 skipped (1162)
522 × [ioredis] Unhandled error event: Error: read ECONNRESET
```

101 *files* failed in setup while only 3 individual tests did. This is not a
harness bug that can be patched — it is a destructive test that requires
exclusivity. **Do not re-enable parallelism** without first isolating
`state-persistence.test.ts` into its own run.

**It is not one file.** 15 non-minikube-live files restart shared infrastructure:

```
clear-slash-command  compact-summary  credential-broker-authz
credential-injection-istio  credential-injection  inbound-message-persistence
orchestrator-metrics  orchestrator-restart-resilience  orchestrator
search-slash-command  specialist-catalog  state-persistence
tool-job  tool-selection-provenance  tool-selection-sweep
```
They `rollout restart` `deployment/kubeclaw-channel-http` (4 files),
`kubeclaw-credential-broker`, the orchestrator (several), or `delete pod
kubeclaw-redis-0`. Isolating `state-persistence` alone would NOT have been enough.

**Resolution — two-phase run.** Serial-everything is safe but ~3 min/file ≈ 7h,
and a repeatability proof needs two runs. So:

| Script | What |
|---|---|
| `npm run test:e2e:parallel-phase` | the 79 non-destructive files, in parallel |
| `npm run test:e2e:bounded-phase` | the 52 bounded files, at `KC_E2E_BOUNDED_WORKERS` (default 2) |
| `npm run test:e2e:serial-phase` | the 16 destructive files, one at a time |
| `npm run test:e2e:3phase` | all three, in order |
| `npm run test:e2e` | unchanged — everything serially (always safe, slow) |

Selected by `KC_E2E_PHASE`. Verified no destructive file leaks into the parallel
phase. Commits `0366ea6` (serial default), two-phase split added later.

**2026-08-30:** the combined entry point was `test:e2e:2phase` and ran parallel +
serial ONLY -- the bounded phase was carved out of DESTRUCTIVE afterwards and the
combined script was never updated, so all 52 bounded files had silent, permanent
zero coverage for anyone running the committed command. Renamed to `3phase` and
guarded by `e2e/phase-coverage.test.ts` (runs in the fast unit suite).

### 2.6 The quarantine had to grow from 15 files to 50 — and it still may not be enough

Two two-phase runs at the same commit, same 128-file parallel phase:

| Run | Tests failed | Tests passed |
|-----|--------------|--------------|
| T1  | **3**        | 774          |
| T2  | **28**       | 720          |

Still not repeatable. The 15-file quarantine (grep for `delete pod` / `rollout
restart`) was too narrow. A broader search for cluster mutation —
`kubectl apply|patch|delete`, `helm install|upgrade|uninstall`, `rollout restart` —
finds **50 of 128 files**, and only **10** files in the whole suite isolate
themselves with `setupTestCluster` (own namespace + helm release).

So roughly **40 files mutate shared cluster state with no isolation**. That is an
architectural property of the suite, not a race that can be patched in the
harness. Parallelism is only safe for files that either touch nothing shared or
own their own namespace.

Quarantine now covers all 50 mutating files: parallel phase = 76 files.

**The real fix, if fast parallel runs are wanted:** migrate the unisolated
mutating files onto `setupTestCluster` (per-test namespace + release), the
pattern 10 files already use. That is a substantial refactor, not a config change.

### 2.2 `probeLiveLlm` could not tell the mock from a real provider
`LIVE_BASE_URL` defaults to `http://localhost:11434/v1` — Ollama's port, which
is **exactly what `e2e/lib/mock-llm-server.ts` binds**. The mock answers
`/models` convincingly, so `probeLiveLlm()` reported "provider available" and
provider-dependent tests ran against canned replies and failed on content.
Whether that happened depended on whether some *other* file had the mock up,
i.e. on run composition — a direct source of irreproducibility.

Fix: mock exposes `GET /control/identity` → `{mockLlmServer: true}`;
`probeLiveLlm` rejects it with an explicit reason. Commit `87d9f95`.

Six files gate on this: `clear-slash-command`, `compact-summary`,
`group-queue-concurrency`, `live-llm`, `specialist-catalog`,
`specialist-mention-routing`.

### 2.3 Port-forward teardown race poisoned the *next* run
`global-setup.ts` `pkill`ed the stale Redis port-forward then slept a fixed
**500ms**. `pkill` returns on signal-send, and the forward is a
`bash -c "while true; do kubectl ...; done"` wrapper whose inner `kubectl` is a
separate process that outlives its parent briefly. Killing a run and starting
another immediately gave:

```
Error: Redis port-forward to localhost:16379 failed after 30s.
```

Fix: poll until the port genuinely accepts no connections (20s budget).
Commit `75f23c2`.

### 2.4 Mock-LLM refcount leaked permanently
The cross-process refcount was a **bare integer in a file**, decremented only on
clean teardown. Any killed run leaked its increment forever, so the server owner
waited the **full 30s timeout at every file teardown**, across runs, until
someone deleted the file by hand. Observed leaked value: `3`.

Fix: store one PID per line, filter dead holders via `process.kill(pid, 0)`.
Self-healing. Commit `2f65678`.

### 2.5 `maxRetriesPerRequest: null` broke ACL tests
An earlier fix set `maxRetriesPerRequest: null` on the shared test Redis client
so in-flight commands survive a Redis blip. Side effect: a command in flight when
Redis restarts retries **forever** in the background — `Promise.race`'s timeout
abandons the local `await` but cannot cancel the command. This broke
`redis-acl-isolation` AC4/AC5.

Resolution (bisected one element at a time, under *real* contention):

| Variant | Result |
|---|---|
| `maxRetriesPerRequest: null` + retry loop + swallowed cleanup | ACL AC5 fails |
| Full revert (no retry loop, no swallow) | ACL AC2 fails — uncaught error from a global hook kills an unrelated test |
| **retry loop + swallow kept, `maxRetriesPerRequest: 3`** | **5/5 pass** |

The connect-retry loop and the bounded/swallowed `beforeEach` cleanup are both
**load-bearing** — do not revert them. Commit `d0bb78a`.

---

## 3. Mistakes made — do not repeat these

### 3.1 Counting `✓`/`×` while ignoring `↓` skips
~92% of this suite skips. Grepping only for pass/fail lines makes a healthy run
look catastrophically slow. **This happened twice.** It caused a *parallel* run
at 92/143 files — perfectly healthy — to be misread as stalled.

The follow-on error was worse: having spotted the miscount, I then applied the
correction to the *serial* run too and declared its "~7h" estimate fictional. It
was not. Measured properly by files-touched, serial really is ~3 min/file ≈ 7h.
So a correct number was discarded along with an incorrect one. **Check which run
a correction actually applies to before generalising it.**

Correct progress check:
```
grep -oE 'e2e/[a-z0-9.-]+\.test\.ts' run.log | sort -u | wc -l   # files touched / 143
grep -cE '^ *✓ ' run.log; grep -cE '^ *× ' run.log; grep -cE '^ *↓ ' run.log
```

### 3.2 Running `git merge` from inside a worktree
`cd <worktree> && git merge <that-same-branch>` is a **no-op** (merging a branch
into itself), and `git diff --stat` afterwards shows the worktree's own diff,
which looks like success. This happened **three times**. Always merge from the
main checkout, and **verify by reading the merged file content**, not the exit
code.

### 3.3 `pgrep -f PATTERN` matches the command running it
Produced three false "leaked process" alarms, and one invalidated attempt to
verify a process-group kill. Use a bracketed pattern (`child_[T]AG`) or check
PID liveness with `process.kill(pid, 0)` / pidfiles instead of cmdline matching.

### 3.4 Deleting `storage-provisioner` expecting it to be recreated
It is a **standalone pod**, not a Deployment — nothing recreates it, and without
it every PVC stays `Pending`. Restore with
`minikube addons disable storage-provisioner && minikube addons enable storage-provisioner`,
then verify with a real PVC bind before trusting any test result.

### 3.5 A/B testing without reproducing the contention
Comparing two `setup.ts` variants using a 2-file run generated **no contention**,
so the pre-change version looked clean and I wrongly concluded "we regressed a
passing test". Adding `state-persistence.test.ts` (which restarts Redis) showed
*both* variants were broken, differently. **Include the destructive file when
A/B testing Redis behaviour.**

### 3.6 Attributing a benefit to the wrong change
Claimed the Redis connect-retry "exposed" 5 silently-skipped tests in
`group-queue-concurrency`. It did not — that file gates on `probeLiveLlm`, so the
port-11434 collision decided whether it ran. Check what a file's `shouldSkip`
actually depends on before crediting a change.

### 3.7 Enumerating known races and concluding "parallel is safe now"
Three races were fixed at source, so parallel was retested — and collapsed via a
**fourth** race (§2.1) that none of the fixes touched. Absence of *known* races
is not evidence of safety.

### 3.8 Telling agents to run `prettier --write` across `e2e/**`
`e2e/` has **never** been prettier-formatted — `npm run format` is scoped to
`src/**/*.ts`, and 167 e2e files fail `prettier --check` on clean `main`. A
repo-wide `--write` reformatted 177 files and buried the real change. Format only
files you actually edited.

### 3.9 Subagents parking on background runs
Five separate agents ended their turn with "waiting for the background run" —
which ends the turn, so nothing wakes them and no report arrives. Instruct agents
to **poll their own runs to completion inside the turn**.

---

## 4. Environment facts that bite

- **Worktrees start ~51 commits stale.** Always `git fetch . main && git merge FETCH_HEAD`
  and verify with `git log --oneline -1` before reading source.
- **Worktrees do not share `node_modules`.** Expect to `npm install` at the root
  and in `container/agent-runner/`.
- **`tsc --noEmit` typechecks no test file.** Root `tsconfig.json` has
  `include: ["src/**/*"]` and `exclude: ["**/*.test.ts"]`. To typecheck tests,
  use an ad-hoc config including `e2e/**/*.ts` + `src/**/*.ts`. Pre-existing
  baseline: **366 errors** — only judge errors on lines you added.
- **`e2e/results/test-results.json` is a tracked generated artifact.** Every run
  dirties it; it has caused a merge conflict and a blocked checkout. Consider
  gitignoring it.
- **sql.js clobber.** `src/db.ts` is fully in-memory; `src/capabilities/health.ts`
  (`PROBE_INTERVAL_MS = 30_000`) flushes the whole DB over the file every 30s.
  Seeding fixtures into a *running* orchestrator pod is a race you usually win
  and sometimes lose — and a clobbered seed makes absence-assertions pass
  **vacuously**. Working pattern in `e2e/tool-selection-sweep.test.ts`: scale the
  Deployment to 0, seed via a helper pod on the same PVC, scale back to 1.
- **LLM provider credentials are wired up (2026-08-30).** `.env.test.local`
  (gitignored via `.env*.local`, mode 0600) holds `LIVE_LLM_BASE_URL`,
  `LIVE_LLM_MODEL` and `LIVE_LLM_API_KEY`, pointing at OpenRouter
  (`openai/gpt-4o-mini`). Both `vitest.live-llm.config.ts` and
  `vitest.minikube-live.config.ts` load that file themselves -- no manual
  `source` needed. Recreate it from the key at `~/openrouter-api-key`:

  ```sh
  set -a; . ~/openrouter-api-key; set +a
  umask 077
  { echo "LIVE_LLM_BASE_URL=https://openrouter.ai/api/v1"
    echo "LIVE_LLM_MODEL=openai/gpt-4o-mini"
    printf 'LIVE_LLM_API_KEY=%s\n' "$OPENROUTER_API_KEY"; } > .env.test.local
  ```

  `npm run test:live-llm` passes 7/7 in ~18s (no cluster needed).

- **The live suite needs a model that can drive an agentic bootstrap.**
  `openai/gpt-4o-mini` CANNOT: globalSetup's http-channel bootstrap burns all
  20 tool rounds (`MAX_TOOL_ROUNDS`, container/agent-runner/src/index.ts:1006)
  producing no channel, and every dependent test then fails for unrelated-looking
  reasons. Measured on e2e/minikube-live-bash-echo.test.ts, clean namespace each time:

  | model | bootstrap | result |
  |---|---|---|
  | `openai/gpt-4o-mini` | exhausts 20 tool rounds | globalSetup fails, 0/0 tests |
  | `anthropic/claude-sonnet-4` | ok | 1/1 passed, 190.8s |
  | `z-ai/glm-5.3` | ok | 1/1 passed, 184.9s |

  **Use `z-ai/glm-5.3`** -- same result as sonnet-4 at ~3.4x lower output cost.

- **The bootstrap Job reports `Complete` (exit 0) when the agent aborts on
  MAX_TOOL_ROUNDS.** A failed bootstrap is indistinguishable from a successful
  one by Job status; you must grep the pod log for "reached in bootstrap,
  aborting". Unfixed -- see the failed-measurement rule in WRITING_E2E_TESTS.md.
- **The cluster degrades over long sessions.** After ~21h of churn:
  `storage-provisioner` and `cilium-operator` in CrashLoopBackOff, 41 pods across
  18 namespaces, API server intermittently refusing connections, `etcdserver:
  request timed out`. Symptoms look like code failures but are not. Check
  `kubectl get pods -A | grep -v Running` and host load before believing a run.

---

## 5. Measurements

| Run | Config | Result |
|-----|--------|--------|
| Baseline | parallel, degraded cluster | 26 failed / 839 passed / 296 skipped |
| Repeat | parallel, same commit | 17 failed / 843 passed / 292 skipped |
| After defect fixes + cluster reset | parallel | 6 failed / 872 passed / 274 skipped; **0 infra errors** (was 13) |
| Parallel with all singleton races fixed | parallel | **101 files failed**, 3 tests failed, 1096 skipped, 522 ECONNRESET |
| Two-phase (parallel phase only — serial phase was skipped by a `&&` bug) | 17 files failed, **3 tests failed, 774 passed**, 252 skipped, **0 ECONNRESET** |

The two-phase split works: passes went 59 → 774 and ECONNRESET 522 → 0 versus the
all-parallel run. Note the `&&` in the original `test:e2e:2phase` short-circuits
whenever the parallel phase has any failure, silently skipping the serial phase —
fixed to run both and OR the exit codes.

---

## 6. Open issues

1. **Skip rate.** ~1096 of 1162 tests skipped in the last parallel run; ~296 in
   healthier runs. A suite that reliably skips most of itself is reliably testing
   little. Worth confronting separately from repeatability.
2. **Non-shared Redis clients** still carry default `maxRetriesPerRequest`
   (errors showed `limit (which is 3)` from clients other than the shared one).
3. **`retry: 1` under CI** masks flakes rather than surfacing them.
4. **`state-persistence.test.ts` needs isolation** if parallelism is ever wanted
   back — it is the blocker, not the mock server.
5. **Two `kubeclaw-live` capability pods** have been in CrashLoopBackOff for 25h
   (300+ restarts). Unrelated to the suite but they add cluster churn.

---

### 2.7 CORRECTION: the isolation target is 9 files, not 40 — and `setupTestCluster` is not the answer

Two corrections to §2.6, both material:

**(a) `setupTestCluster` takes a GLOBAL LOCK.** `e2e/lib/per-test-cluster.ts:248`
acquires `/tmp/kubeclaw-e2e-cluster.lock` before doing anything. Every file using
it is serialised against every other file using it. Migrating files onto it buys
correctness but **zero parallelism** — the opposite of the goal. The earlier
recommendation to "migrate onto `setupTestCluster`" was wrong.

**(b) Only 9 files actually share the `kubeclaw` namespace.** Of the 50
cluster-mutating files, **40 already use their own namespace** (typically
`process.env.SOME_TEST_NAMESPACE || 'kubeclaw-<purpose>'`). The real refactor
target is the 9 that touch the shared one:

```
credential-broker-authz      credential-injection      credential-injection-istio
orchestrator                 orchestrator-metrics      per-group-mcp-consumer-e2e
state-persistence            tool-job                  tool-job-result
```

`helm-chart-template.test.ts` was a false positive — its only `helm install` match
is inside a comment; it is pure `helm template`, no cluster interaction.

**`state-persistence.test.ts` is the single highest-value file**: it deletes the
shared `kubeclaw-redis-0`, which is what produced 522 ECONNRESET and 101 failing
files. Isolating that one file removes the largest blocker to parallelism.

Approach: give each of the 9 its own namespace/release following the idiom the
other 40 already use. Explicitly NOT `setupTestCluster`, because of (a).

## 6b. Serial determinism — measured

Same 4 files (`tool-job`, `redis-acl-isolation`, `unicode-roundtrip`,
`job-lifecycle`), run twice serially, failure sets diffed:

```
RUN 1: Test Files 4 passed (4) | Tests 22 passed (22)
RUN 2: Test Files 4 passed (4) | Tests 22 passed (22)
FAILURE SET DIFF: IDENTICAL
```

Two of those files (`redis-acl-isolation`, `tool-job`) are exactly the ones that
diverged between the two parallel runs. They are stable under serial execution.

**Caveat, stated honestly:** both runs were green, so the diff was empty-vs-empty.
That demonstrates *stability*, not that identical failures reproduce. A stronger
proof would sample files with known persistent failures. Full-suite serial
repeatability was never measured — it needs 2 × ~7h.

**Current recommendation:** serial (`npm run test:e2e`, the committed default) is
the configuration to trust. Two-phase (`test:e2e:2phase`) is faster and much
better than all-parallel, but is **demonstrably not repeatable** (T1=3 failures,
T2=28) and should only be used for quick signal, never to judge a change.

---

## 7. Definition of done

**Two consecutive serial runs producing the same failure set.** Not a lower
failure count — the same *set*. A single green run proves nothing about
repeatability, which is the property that was missing.

---

## 8. Namespace isolation — done (2026-08-27)

All 9 files that shared the `kubeclaw` namespace now install their own Helm
release into their own namespace. Verified test counts before/after, so no
coverage was traded for isolation:

| file | tests | assertions |
|---|---|---|
| `orchestrator.test.ts` | 8 → 8 | 21 → 21 |
| `orchestrator-metrics.test.ts` | 9 → 9 | 17 → 17 |
| `tool-job.test.ts` | 1 → 1 | 3 → 3 |
| `tool-job-result.test.ts` | 4 → 4 | 10 → 10 |
| `state-persistence.test.ts` | 24 → 24 | — |
| `credential-injection.test.ts` | 15 → 15 | — |
| `credential-injection-istio.test.ts` | 19 → 19 | — |

`credential-broker-authz.test.ts` and `per-group-mcp-consumer-e2e.test.ts` were
already isolated and needed no change.

**Blast-radius proof.** With the (now isolated) Redis being deleted concurrently,
`unicode-roundtrip` passed 5/5 with **0 ECONNRESET**, `tool-job` 9/9,
`credential-injection` 15/15. The same overlap previously produced 522 ECONNRESET
and 101 files failing in setup.

### False positive worth remembering

`state-persistence.test.ts` still contains `const NAMESPACE = 'kubeclaw';`. That
is a **Redis key prefix, not a Kubernetes namespace** — the line above it says so.
A `grep` for `'kubeclaw'` flags this file as un-isolated. It isn't. Read the
declaration, don't match the string. (This is mistake #3-class: pattern-matching
a token instead of its meaning.)

### Bugs found while isolating (none were the goal)

1. `orchestrator.test.ts` IPC test published to the isolated Redis but subscribed
   to `process.env.REDIS_URL` (the shared one) — the round trip could never succeed.
2. `credential-injection.test.ts`'s audit-only branch never deleted its namespace,
   leaking one namespace per run.
3. `orchestrator.test.ts`'s pod-readiness helper treated a container's `lastState`
   as evidence of a permanent crash. Kubernetes never clears `lastState` after a
   successful restart, so a transient first-boot crash false-flagged forever.

## 9. Duplicate local ports — the *other* parallelism blocker

Namespaces were not the only shared resource. Five pairs of files hard-coded the
same `localhost` port for `kubectl port-forward`; in parallel, whichever lost the
race failed to forward.

```
14097  skills-slash-command   / clear-slash-command
14119  helm-upgrade-preserves-data / rate-limit
14131  tool-job-timeout       / cors-preflight
14140  gif-webp-attachment    / rate-limit-status
16383  tool-job-result        / state-persistence   <- introduced by the isolation work itself
```

Fixed in `cd0336a` by moving one of each pair to 14168–14171 / 16385.

**Check before adding a test that port-forwards:**

```sh
cd e2e && grep -rhoE "(PORT|Port)[A-Za-z_]* *= *1[4-9][0-9]{3}" *.test.ts \
  | grep -oE "1[4-9][0-9]{3}" | sort | uniq -cd
```

Empty output = no collisions. Note the isolation work *created* one of these
collisions — isolating a namespace does not isolate a port, and it is easy to
pick a "free" port that a sibling file already took.

---

## 10. Repeatability achieved for the parallel phase (2026-08-28)

**Result: three consecutive runs, identical failure sets (all empty), 109/118/116s,
84 files.** This is the first time in this work that repeated runs agreed.

Getting there required five mechanisms, found in this order. Each was invisible
until the previous one was fixed, which is why earlier two-run comparisons kept
producing contradictory conclusions.

### 10.1 Duplicate local ports (commit cd0336a)
Five pairs of files hard-coded the same `localhost` port. See §9.

### 10.2 The global cluster lock vs. the phase split (commit 80d54a3)
`setupTestCluster()` takes `/tmp/kubeclaw-e2e-cluster.lock`, so its callers are
serialised against each other **no matter which phase they run in**. Six of the
11 callers were in the parallel phase, where they queued behind one another —
and the queue wait happens inside vitest's `beforeAll`, whose hook timeout knows
nothing about the lock. A different arbitrary subset died with
`Hook timed out in 600000ms` each run (run 1: `tool-job-oomkill`; run 2:
`gif-webp-attachment`, `tool-job-timeout`). Nondeterminism by construction.

Moving lock-takers to the serial phase cost nothing (they were already
serialised) and took the parallel phase from **984s to 82s** — the lock queue
*was* the critical path.

`e2e/serial-phase-membership.test.ts` now enforces this automatically.

### 10.3 Shared mock-LLM state (commits 0b67361, bc603ad)
Two distinct bugs:
- `startMockLLMServer` reset the refcount file to `'0'` on the new-server path,
  erasing the registrations of forks using the server *right now*. The wiping
  fork then saw refcount 0 at teardown and closed the shared server out from
  under its peers — `mock-llm-toolcall` failed all 6 tests with `fetch failed`.
  The reset was a leftover from the bare-count era: under PIDs it is redundant
  (`livePids()` already drops dead holders) **and** harmful.
- `stopMockLLMServer` released the shared registration *before* the
  `usageCount > 0` early return, advertising a process as finished while it kept
  issuing requests.

Separately, files that **assert on** shared mock-LLM state (its tool-call queue
or response templates) cannot run in parallel with anything that issues a chat
completion — a neighbour dequeues their entry. Five files do this; all are now
serial. Reason (3) in the config.

### 10.4 The global teardown had NEVER run (commit c518699)
`global-setup.ts` exported setup as `export default` and teardown as a **named**
export. Vitest only honours a named `teardown` alongside a named `setup`. So the
port-forward cleanup, `helm uninstall` and namespace deletion never executed —
for the entire life of the file. Verified with a sentinel file: absent before,
written after.

Fix: return `teardown` from `setup`, which is vitest's supported shape.

### 10.5 Interrupted runs poisoned every later run (commit 55a0288)
**This was the ~1-in-4 whole-run stall.** The redis forward is a detached
`while true; do kubectl port-forward ...; done`. Teardown killed only the bash
wrapper, so the `kubectl` child it had most recently spawned survived as an
orphan still holding port 16379. Every killed run added another. Setup's
eviction took `head -1` and killed a single PID, so with two or more holders it
killed one and the next immediately bound the port — eviction never converged
and setup hung past all its bounded waits.

Self-perpetuating: one interrupted run degrades every later run until someone
kills the orphans by hand. Combined with §10.4 (teardown never ran at all), this
had been accumulating indefinitely.

Fixes: teardown kills the process **group**; setup evicts **every** holder and
retries until the port is free. Regression tested — a run killed mid-flight left
2 orphan kubectls + 1 wrapper, and the follow-up run that previously hung
completed in 175s with 0 orphans left.

### 10.6 Cluster drift (commits c518699, 55a0288)
Tests with randomised group folders make the orchestrator provision
`<capability>-<groupHash>` Deployments; a new random group means a new hash, so
each run leaks fresh ones. Measured **43 leaked Deployments**, up from 5 earlier
in the same session, most stuck in `ImagePullBackOff` retrying forever, host load
average above 12.

This is a *repeatability* problem, not tidiness: each run started from a dirtier
cluster than the last, so run N+1 was slower and flakier than run N. **That drift
silently invalidated every two-run comparison made before it was found.**

The sweep discriminates on **age, not readiness** — per-group capabilities scale
to zero by design (`per-group-capability-wake-from-zero.test.ts`), so 0 replicas
is routinely healthy. A readiness filter would have deleted 43 including live
ones. Threshold is 10 min (a run is ~2 min); at 1h the leak outpaced the sweep
(32 → 34 → 36 over three runs). After the fix: 38 → 8, then stable at 8–10.

## 11. Mistakes made in this round

10. **Read a 300s "stall" as a reproduction without checking what I launched.**
    The hunt loop was missing `KC_E2E_PHASE=parallel`, so it ran the whole suite
    *serially*, where ~3 min for one file is normal. Expecting a stall made me
    see one. Always echo the command being measured.
11. **Filtered the leaked-deployment sweep on readiness.** Would have deleted
    healthy scale-to-zero capabilities. The dry run caught it. Dry-run any
    destructive sweep and read the KEEP list, not just the DELETE list.
12. **`grep` for `'kubeclaw'` flags `state-persistence.test.ts` as un-isolated.**
    That constant is a Redis key prefix, documented as such one line above. Read
    the declaration, not the token.
13. **Backticks in a `-m` commit message got executed by the shell.** zsh ran
    `helm uninstall` (harmless — it failed on missing args) and stripped three
    fragments from the message. Use `-F file` with a quoted heredoc.
14. **Trusted a heuristic classification of "why is this file serial".** It
    reported 34 of 61 files as having no reason to be serial, while also marking
    `phase-1-infrastructure` as clean when it demonstrably uses `-n kubeclaw`.
    Do not mass-migrate on a grep; that is how the quarantine list got so big.

## 12. What is NOT yet established

- **The serial phase (61 files) has never been measured**, for time or for
  repeatability. Claims about "the suite" being reliable cover the parallel
  phase only.
- The two `phase-3-hook-capability` failures that were stable across the two
  earliest runs are now inside the serial phase and remain uninvestigated.
- Whether the 34 files with no apparent reason to be serial can safely move back
  to parallel. Doing so is the main remaining lever on total wall time.

---

## 13. Migrating files back to parallel: tried, measured, reverted

Hypothesis: the 61-file serial phase (~270s/file, **~4.6h projected**) is mostly
files quarantined defensively rather than for cause, so many could return to the
parallel phase and cut total wall time.

15 candidates were checked individually — every one had its **own namespace and
its own unique port**, and its `helm install` targeted only its own namespace,
which is exactly how the 40 already-parallel files operate. On that evidence they
looked safe.

**They were not.** Result with all 15 moved to parallel:

```
before:  83 files, ~110s, 0 failures, repeatable over 3 runs
after:   98 files, 439s, 6 file-level failures — ALL SIX were migrated files
```

The six failed in `beforeAll` (setup), not in assertions. **The binding constraint
is node capacity, not per-file isolation.** Each of these files does its own
`helm install` + rollout wait; fifteen more of those at once overwhelms the single
minikube node and they time out during setup. Reverted.

The lever on the serial phase is therefore NOT "isolate more files". It would be
bounded concurrency — a third phase running helm-installing files a few at a time
— or a bigger node. Isolation is necessary but not sufficient.

### Mistake 15: a vacuous "IDENTICAL"

The validation batch reported `failures=0` three times and `ALL THREE IDENTICAL`.
All three runs had actually hit their 400s `timeout` (`rc=124`) and produced **no
FAIL lines because they never finished** — so the comparison was three empty files
against each other. Always check the exit code before believing a green diff; this
is the same shape as the earlier "counted ✓/× and ignored ↓ skips" error.

### Mistake 16: fixed the neighbour of the root cause

`job-lifecycle` was the suite's most persistent flake. First fix raised
`waitForJobCompletion`'s client-side budget 60s → 150s. The test then failed
again with a *different* error: `DeadlineExceededError`, because the Job manifest
itself set `activeDeadlineSeconds: 60`. That is a Kubernetes-side deadline — the
API server kills the Job when it expires regardless of how long the client waits.
Raising the client budget could never have fixed it.

When a timeout fix doesn't take, check whether the deadline that fired belongs to
someone else entirely.

---

## 14. The "client wait shorter than the work's own deadline" bug class

Two of the last flakes were the same bug wearing different clothes. Both are
worth recognising on sight, because the obvious fix is the wrong one.

**`job-lifecycle`** (commit fc69a3b). Failed ~30% of runs. First fix raised the
client budget `waitForJobCompletion(job, 60_000 -> 150_000)`. It failed again,
now with `DeadlineExceededError`, because the Job manifest set
`activeDeadlineSeconds: 60` — a *Kubernetes-side* deadline. The API server kills
the Job when that expires no matter how patient the client is, so raising the
client budget could never have worked. Fixed by raising the Job's own deadline to
240s, above the 150s client wait. Confirmed necessary: a later passing run took
**105s** for that job, well past the old 60s limit.

**`tool-execution`** (commit after it). Polled 90s for a result while creating the
tool job with `'timeout', '120000'`. The client deadline was *shorter than the
work's own deadline*, so it aborted healthy jobs and called it a failure. Poll
raised to 180s.

**The rule:** a client-side wait must be longer than the deadline of the thing it
is waiting for. When it isn't, the test fails while the system under test is
behaving correctly — and the failure looks like flakiness, so the reflex is to
widen the client budget, which is the knob that cannot fix it.

**When a timeout fix doesn't take, find out which deadline actually owns the
work.** Widening the one in front of you is a coin flip.

### Sweep for the pattern

```sh
cd e2e && for f in *.test.ts; do
  grep -qE "activeDeadlineSeconds|'timeout', *'[0-9]+'" "$f" || continue
  grep -nE "activeDeadlineSeconds: *[0-9]+|'timeout', *'[0-9]+'|pollToolResult\(|waitForJobCompletion\(" "$f" \
    | sed "s|^|$f:|"
done
```

Compare each pair **by hand**. An automated min/max comparison produces false
positives: it flagged `job-lifecycle`'s `waitForJobCompletion(job, 30_000)`, which
is the *deliberate* deadline-exceeded test correctly paired with
`activeDeadlineSeconds: 5`.

### Latent, not fixed: the minikube-live suite

`minikube-live-agent-catalog.test.ts` and `minikube-live-tool-pods.test.ts` both
poll 60s against a 300s job deadline — the same shape. They are **excluded** from
`vitest.e2e.config.ts` (they belong to `vitest.minikube-live.config.ts`), so they
did not affect any measurement here and were deliberately left alone rather than
changed blind. Check them before trusting that suite.

---

## 15. Final state (2026-08-28)

### Parallel phase — repeatable

**5 consecutive runs in the final configuration, identical results, all with real
exit codes (never a timeout kill):**

```
run G  108s  0 failures      run J  106s  0 failures
run H  150s  0 failures      run K  129s  0 failures
run I   88s  0 failures
```

83 files, ~630 tests, ~90–150s. Before this work the same suite took ~7h serially
and gave 26 vs 17 failures on two runs at the same commit.

### Serial phase — one file measured, deterministic

`phase-3-hook-capability.test.ts` run twice in isolation produced **identical
non-empty failure sets** (2 failed / 11 passed both times, same two tests, ~440s
each). Matching *non-empty* sets is much stronger evidence than matching empty
ones — it shows the outcome is reproduced, not merely absent.

The phase as a whole (61 files, ~270s/file, **~4.6h**) has still never been run
end to end. Two runs would be ~9h.

### Those 2 failures are a REAL DEFECT, not flakiness

They reproduce exactly with the file running alone, zero contention. The pattern
is diagnostic:

| test | tool.pre | tool.post |
|---|---|---|
| mutation chains to the next hook | ✓ | **✗** |
| fails closed when a hook times out | ✓ | **✗** |

Both failures are the `tool.post` counterparts of passing `tool.pre` tests.

- `chains a tool.post mutation to the next hook` — the second hook does not
  observe the first hook's rewritten result.
- `fails closed at tool.post when an individual hook times out` — the raw result
  reaches the LLM instead of being withheld. **This one is a security-relevant
  fail-open**: a redaction hook that hangs lets unredacted output through.

Investigated and NOT explained by: `src/hooks/dispatcher.ts` (the loop correctly
feeds the mutated `result` into the next request and returns the withheld message
on failure), the call site (`src/runtime/direct-llm-runner.ts:1523` assigns the
return value straight into the tool message), or a stale image (global-setup
rebuilds orchestrator/agent on source change). Needs dedicated debugging —
it is a product bug, not a harness one, and was hidden all session behind the
assumption that e2e failures were flakiness.

### What is still NOT established

- Serial-phase repeatability beyond that single file.
- Whether the ~4.6h serial phase can be shortened. §13 shows the lever is
  **bounded concurrency or a bigger node**, not more isolation — 15 fully
  isolated files moved to parallel still failed, because each does its own
  `helm install` and the single minikube node cannot absorb them.

---

## 16. RETRACTION of §13, and the biggest find: 31 files aimed at a cluster that isn't there

**§13 concluded "the binding constraint is node capacity, not isolation". That
conclusion is wrong and is retracted.**

31 e2e test files hard-coded the kubectl context `'kind-kubeclaw-e2e-istio'`.
That context exists only on a machine that has run the Istio kind-cluster setup.
Everywhere else — including on a perfectly healthy minikube — every one of them
fails 100% of the time with:

```
Kubernetes cluster unreachable: context "kind-kubeclaw-e2e-istio" does not exist
```

They fail in about 2 seconds, so **the suite looked fast while roughly a quarter
of it was testing nothing at all.**

### How this hid, and how it produced a wrong conclusion

Nearly all 31 sit in the serial phase, which has never been run end to end. The
only time any of them ran was the §13 experiment that briefly moved 15 files to
the parallel phase. Six failed — and **the six that failed were exactly the six
kind-pinned files in that batch**. I attributed it to fifteen concurrent
`helm install`s overwhelming the node. The node was never the problem.

The tell was there and I missed it: the failures were in `beforeAll`, and a
capacity problem would have hit the *other* nine files too, not precisely the six
with a distinguishing property.

### Fix

All 31 resolve through `e2e/lib/kube-context.ts`, which returns `'minikube'`.
**This suite targets minikube only.** `KUBECLAW_E2E_KUBE_CONTEXT` survives only
for a non-default minikube *profile* (`minikube -p ci` names its context after
the profile) — it is not a way to aim the suite at another cluster type.

### The suite is now SLOWER, and that is correct

These files now do real helm installs and real assertions instead of erroring on
contact. Bounded phase, shard 2 (7 files): **15 passed, 0 failed**, where before
they died instantly. Both bounded shards now exceed a 560s measurement window
that shard 1 previously cleared in 123s — because the work is real now.

Any historical timing in this log that predates this fix is measuring a suite
with ~25 files short-circuiting. Treat those numbers as optimistic.

### Mistake 17: ran prettier across e2e again

`npx prettier --write` on the touched files turned a 2-lines-per-file change into
**2857 insertions across 35 files**. `e2e/` has never been prettier-formatted —
this is mistake #2 in §3, repeated. Caught by reading `--stat` on the commit,
reset, and re-applied surgically (158 insertions). **Never run prettier over
`e2e/`; `npm run format` is scoped to `src/**/*.ts` for this reason.**

---

## 17. Why the suite cannot hit 20 minutes by tuning concurrency

### The unit of work is a helm install, and it costs ~100s

Profiled a single install of the standard e2e configuration (http channel +
orchestrator + redis) on an idle cluster:

```
helm upgrade --install returns      3-4s
all three pods Ready              ~100s
```

**`helm` is not the bottleneck — pod readiness is**, and the chain is largely
serial: namespace create → PVCs bind → pods schedule → redis Ready →
orchestrator Ready → channel Ready.

### The arithmetic

51 e2e files perform a helm install (27 BOUNDED, 11 SERIAL, 13 PARALLEL).

```
51 installs x 100s = 85 minutes of install work
```

To fit that in 20 minutes needs ~4.5x sustained effective concurrency. Measured
efficiency is far worse than linear: bounded phase, 11 files at 6 workers took
**408s** where perfect scaling predicts ~183s — about 45% efficiency, on 12
cores, and 6 workers already produced `Timed out waiting for Redis pod Running`.

**Concurrency alone cannot get there.** The lever has to be fewer or cheaper
installs:
- give tests a way to install only the components they use (many need the
  channel but never touch the orchestrator, and vice versa) — fewer pods means
  a shorter dependency chain, not just less CPU;
- share one release across read-only tests, accepting that shared state is
  exactly the flakiness source this log spent its length eliminating.

### Rejected: probes.fastStartup

The orchestrator's readiness probe has `initialDelaySeconds: 30`, which looked
like an obvious 30s of dead time per install. Added a `probes.fastStartup` flag
(2s instead of 30s), measured it properly, and **reverted it**: 104s → 100s,
inside the noise. The orchestrator is not on the critical path; the channel pod
is. Recording it so nobody re-derives the same idea and assumes it works.

### Mistake 18: profiled a misconfigured install and nearly reported it

The first two profiling runs omitted the `channels.http.envVars[...]` mappings
that real tests pass, so `HTTP_CHANNEL_USERS` never reached the pod and the
channel **crash-looped**. That inflated the measurement to 185s and then 303s,
and I was one step from reporting "installs are slow because containers crash
loop" as a finding about the suite. It was a defect in my own `--set` list.

When profiling something the tests do, copy the tests' invocation exactly —
paraphrasing it measures a configuration nobody runs.

---

## 18. Where the ~100s of a helm install actually goes

Instrumented a single install of the standard e2e configuration, capturing pod
conditions, container start/finish times and the full event stream against a
common T0. Critical path is the **channel pod, Ready at +94s**.

| phase | window | cost | what is happening |
|---|---|---|---|
| helm apply | 0 → 5s | **5s** | manifests applied; PVCs created |
| PVC provisioning | 5 → 6s | **1s** | minikube-hostpath is fast |
| scheduler backoff | 6 → 20s | **14s** | see below |
| mount + init sequencing | 20 → 51s | **31s** | FailedMount retry, then 2 init containers |
| container start → Ready | 51 → 94s | **43s** | app listens ~6s in; rest is probe lag |

### The 14s scheduler backoff is avoidable

At +5s every pod fails to schedule:

```
FailedScheduling: 0/1 nodes are available: pod has unbound immediate PersistentVolumeClaims
```

The PVCs finish provisioning at +6s — but the pods are not scheduled until
+20/+25/+26s. That gap is the scheduler's exponential backoff after the failed
attempt, not real work. The cause is `immediate` volume binding: pods are created
before their PVCs bind, so the first scheduling attempt is guaranteed to fail.
A `WaitForFirstConsumer` storage class (or `emptyDir` for tests that do not
assert on persistence) removes the failed attempt entirely.

### The orchestrator's 30s probe delay is real but NOT on the critical path

Orchestrator: container starts at +47s, Ready at +79s = 32s, which is almost
exactly its `readinessProbe.initialDelaySeconds: 30`. So that 30s is pure dead
time — **and this explains why the `probes.fastStartup` experiment in §17 showed
no gain.** Shortening it moves the orchestrator from 79s to ~50s, but the channel
is Ready at 94s, so the install finishes no sooner. Fixing the orchestrator probe
only pays off if the channel's 43s is fixed too.

### The channel's 43s is only partly explained

The app logs `HTTP channel listening` ~6s after its first log line, and `/readyz`
gates only on db + redis (checked: it does **not** wait for the orchestrator, so
the obvious dependency hypothesis is wrong). Yet the first probe fails at +64s
with connection refused and the pod is not Ready until +94s. With
`periodSeconds: 10` the probe cadence accounts for at most ~10s of that.

**~30s here remains unexplained and needs in-pod instrumentation to attribute.**
Recorded as open rather than guessed at.

### Ranked levers

1. **~30s** — the channel's unexplained readiness lag (investigate first; it is
   both the largest block and the critical path).
2. **~14s** — scheduler backoff, fixed by `WaitForFirstConsumer`/`emptyDir`.
3. **~10s** — probe cadence (`periodSeconds: 10` → 2) on the channel.
4. **~28s** — orchestrator `initialDelaySeconds: 30`, but only after (1).

---

## 19. Channel startup: ~19s of Kubernetes client, removed (commit 52c222b)

`@kubernetes/client-node` costs **~19s** to parse and evaluate. Measured in-pod,
and it is **CPU-bound, not I/O**: 2nd and 3rd imports in the same container took
29.8s and 32.5s, no faster than the first. 294MB of `node_modules`, ~7000 JS
files.

Channel pods paid it at every startup through **five** separate static chains,
for orchestrator-only code they never invoke — including one via a *barrel
value-re-export* (`per-group-capabilities/index.ts` re-exports
`RealPerGroupK8sClient`, so every importer of the barrel loads the k8s client).

Result:

```
channel-runner import   27.8s -> 14.9s
channel listening      +92.2s -> +76.0s
install all-pods-ready  95-99s -> 91s
```

`src/channel-startup-graph.test.ts` now fails if any static path is
reintroduced. Fixing five edges one at a time was whack-a-mole; the invariant is
checkable now. Channel pods are also low-privilege by design, so this is an
architecture fix as much as a performance one.

## 20. probes.fastStartup: proposed, measured, rejected — TWICE

First attempt (§17) was reverted as noise. After the channel fix moved the
orchestrator onto the critical path, it looked justified — the orchestrator
reaches Ready at +79s and its `readinessProbe.initialDelaySeconds` is 30.

Re-measured properly on an **unloaded** cluster, 2 samples each:

```
fastStartup=false: 119s, 85s
fastStartup=true:   91s, 92s
```

Variance (85–119s) swamps the difference. And the events explain why: the
orchestrator's `/health` returns **503** at +77s — it is **app-limited, not
probe-limited**. The 30s floor overlaps real startup work rather than adding to
it, so removing the floor exposes an app that still is not ready.

Reverted again. **Do not re-derive this a third time**: the orchestrator's own
startup (~75s) is the constraint, and it legitimately needs the Kubernetes
client, so it cannot use the §19 trick.

### Mistake 19: measured on a cluster I had dirtied myself

The first fastStartup re-measurement returned 155s vs 91s — apparently a
catastrophic regression. Cause: four earlier profiling namespaces
(`kubeclaw-prof5..8`) were still running, 12 extra pods of load on a 12-core
node. I had already logged this exact error once (§17 cleanup) and repeated it.
**Delete profiling namespaces before measuring, and check `kubectl get pods -A`
first.**

---

## 21. Bundling is the lever: 31.6s -> 6.5s per pod start

Measured in-pod, same container, back-to-back:

```
import dist/channel-runner.js  (7000 files)   31605 ms
import a single esbuild bundle                 6496 ms
```

**~25s saved per pod start, 5x faster.** Both the channel and the orchestrator
are on the install's critical path, so this is worth roughly 25s of a ~90s
install — the only lever measured so far that is larger than the noise.

Bundle: `npx esbuild dist/channel-runner.js --bundle --platform=node
--format=esm` → ~9.9MB single file. sql.js bundles fine (must NOT be marked
external, or resolution fails from a non-/app directory).

Open questions before shipping it in the Dockerfile:
- the runtime channel adapter is loaded at runtime from `/runtime/channel-entry.js`
  and must stay external;
- native modules (better-sqlite3) need `--external`;
- esbuild will inline the deferred `import()` calls added in §19 unless code
  splitting is used — but that matters less once the whole graph parses in 6.5s.

## 22. The cluster is now too noisy to measure a 10s win

Repeated identical installs on an idle-ish cluster:

```
90s, 92s, 97s, 85s, 119s, 87s, 118s, 91s, 95s
```

**Range 85-119s (±30%).** Two of the optimisations tried in this session
(`probes.fastStartup`, raising pod CPU limits) produce differences smaller than
that spread, so they are unmeasurable here regardless of whether they help.

**Consequence for future work:** only pursue changes with a mechanism large
enough to clear ~30s, or run A/B pairs interleaved and repeated (5+ each) before
believing a result. Do not accept a single-sample improvement.

### Mistake 20: a --set that silently did nothing

The first CPU-limit A/B used `--set channels.http.resources.limits.cpu=3`. That
path does not exist — channel pod resources come from `channelPod.resources`.
Helm accepts unknown `--set` paths silently, so the "experiment" changed nothing
and the null result looked like evidence that CPU is not the constraint.

**Always `helm template ... | grep` the value you think you are setting before
trusting an A/B built on it.**

---

## 23. Bundling shipped; the bottleneck moved rather than shrank

`scripts/bundle-entrypoints.mjs` bundles `channel-runner` and `index` with
esbuild (wired into the Dockerfile). Channel pod first log: **+86s → +69.8s**.
All pods healthy, zero restarts.

**Install wall time did NOT measurably improve**: 85–92s bundled, against an
85–119s unbundled spread. Re-measuring the phases explains why — the bottleneck
moved to everything *before* the application runs:

| phase | unbundled | bundled |
|---|---|---|
| created → scheduled | ~20s | ~30s |
| scheduled → initialized | ~25s | ~25s |
| main start → Ready | ~43s | 22–33s |

The app phase improved as designed. **Pre-app phases now dominate (~57s of
~90s)**: scheduler backoff on unbound PVCs (§18) plus init containers. Those are
the next lever, and neither is touched by anything tried so far.

### Two traps bundling hit

1. **sql.js must stay external.** CommonJS, uses `__dirname` to find its `.wasm`
   → `ReferenceError: __dirname is not defined`. A banner defining `__dirname`
   does *not* fix it (it would resolve to the bundle's directory, not
   `node_modules/sql.js/dist`), and defining `__filename` collides with
   esbuild's own locals.
2. **Entry-point guards break under bundling.** `admin-shell.ts` used
   `new URL(import.meta.url).pathname === argv[1]` — module *identity*. Merged
   into `dist/index.js`, that fired while the orchestrator booted, starting a
   second admin server: `EADDRINUSE :::9090`, restart loop. Guard now matches
   the entry *filename*.

## 24. probes.fastStartup: rejected a THIRD time

Predicted that once bundling made the app fast, the orchestrator's 30s probe
floor would become binding and `fastStartup` would finally pay. Measured
bundled + fastStartup: **92s, 88s, 84s** — indistinguishable from bundled alone,
and one run restarted (2s delay / 2s period is aggressive). Reverted again.

**Do not attempt this a fourth time** without first fixing the pre-app phases;
the probe floor is not the constraint while scheduling + init cost ~57s.

### Mistake 21: a guard test that could not fail

`src/channel-startup-graph.test.ts` was written against `dist/`. Once bundling
landed, `dist/channel-runner.js` became a single file importing only externals,
so the guard passed **vacuously** — it would not have caught a reintroduced
static import.

Worse, when repointed at `src/`, it *still* could not fail: the regex required
`from` on the same line as `import`, and this codebase writes multi-line imports
— including `import {\n KubeConfig,\n} from '@kubernetes/client-node'`, the
exact edge being guarded.

Both were caught only because the red/green check **refused to go red**. A guard
that has never been observed failing is not a guard. Always verify red, not just
green.

---

## 25. Measured phase costs on a healthy cluster (2026-08-28)

First set of numbers taken after the leaked-PV cleanup, so unlike everything
before §24 these are not distorted by a degraded cluster.

| phase | files | measured | projected |
|---|---|---|---|
| parallel | 77 | 113s | ~2 min |
| bounded @6 | 38 | 30 files in 560s | ~12 min |
| serial | 30 | 14 files in 540s (~38s/file) | ~19 min |
| **total** | **145** | | **~33 min** |

**Worker count is not the lever.** bounded@10 reached the *same* 30/38 files in
560s as bounded@6, with 3 failures instead of 2 and fewer tests passed. Node
capacity per file is the constraint; 6 workers stays.

### The shared-release idea has lost most of its value

Earlier analysis (when a fresh install cost 88s) put "shared release +
`helm upgrade` per test" at ~26 min versus ~77 min of installs. That gap has
closed: a fresh install is now **47s** and a pod-spec `helm upgrade` is **40s**.
Sharing a release also forces those tests to run *serially* against it, whereas
independent installs parallelise. 39 files × 40s serial ≈ 26 min is now **worse**
than parallelised 47s installs. **Do not pursue shared releases for speed** —
the only remaining argument for them is reducing cluster churn.

### What actually stands between here and 20 minutes

The serial phase (~19 min for 30 files) is the dominant block. Of those:
- **11 take the global cluster lock** (`setupTestCluster`), so they serialise
  against each other no matter what phase they are in — roughly 8.6 min.
- 5 assert on shared mock-LLM state.
- The rest mutate shared infrastructure.

The largest untried lever is therefore **narrowing or removing the global
cluster lock** in `e2e/lib/per-test-cluster.ts`. Each caller already installs
into its own namespace, so it is worth establishing what the lock actually
protects before assuming it is load-bearing.

---

## 26. First complete measured full run (2026-08-28)

Run detached so it could outlive the measurement window. **All three phases,
start to finish.**

| phase | files | duration | result |
|---|---|---|---|
| parallel | 77 | **153s** | 634 passed, **0 failed** |
| bounded @6 | 60 | **1951s (32.5 min)** | 31 passed, **19 files failed** |
| serial | 8 | **925s (15.4 min)** | 7 passed, 1 failed (the hook file) |
| **TOTAL** | 145 | **3029s = 50.5 min** | |

Every earlier phase figure in this log was extrapolated from a partial run and
should be treated as unreliable — file costs span ~50x (11s to 460s), so linear
extrapolation does not work. These are the first honest numbers.

### The parallel phase is genuinely healthy

77 files, 634 tests, **zero failures, 2.5 minutes**. If a fast pre-commit signal
is wanted, this is it and it already works.

### The bounded phase is where the problem lives

19 of 60 files failed, and the causes are contention rather than logic:
`kubectl rollout status` failures, helm install failures, hook timeouts. One
install is ~47s; running 60 of them six-at-a-time saturates a 12-core node.

**The suite degrades itself mid-run.** PVs went 62 -> 132 (44 Released) during
this single run: 60 installs x 8 PVCs each. That is the same spiral that
distorted every measurement before §24, now happening *within* one run. The
Released-PV sweep now runs at SETUP as well as teardown, so each phase at least
starts clean.

### storage.ephemeral cannot rescue this

Checked every one of the 19 failing files for whether it could drop PVCs: a file
qualifies only if it never restarts a pod, never scales, and never asserts
persistence. **Only ~8 of 19 qualify**, and each needs individual verification
(`per-group-capability-wake-from-zero` looked safe to a regex but scales to zero
through the orchestrator, so it must keep real storage). Ephemeral is a real
option for a minority of files, not a fix for the phase.

### Mistake 22: a zsh loop that silently did nothing

The first pass at that analysis reported "0 of 19 files are safe" — a decisive
negative that would have closed off the option entirely. Cause: `for f in
$FAILING` in **zsh does not word-split**, so the whole list was one word, every
iteration hit `continue`, and the loop printed nothing. The giveaway was that
not even the "skip" branch printed. **In zsh use an explicit list or `${=VAR}`;
and treat a loop that produces no output at all as broken, not as a result.**

## 27. Where 20 minutes actually stands

Measured total is **50.5 min**. The gap is not schedulable away — bounded alone
is 32.5 min, and raising workers makes it worse (bounded@10 completed the same
number of files as @6 with more failures).

The remaining honest options are a **scope decision**, not a tuning one:

1. **Fast subset for routine use** — the parallel phase: 77 files, 634 tests,
   153s, zero failures today. Full suite reserved for pre-merge.
2. **Reduce what each heavy file installs** — most install the whole stack
   (orchestrator + Redis + channel) when they exercise one component.
3. **Accept ~50 min** for the full suite and focus purely on the 19 contention
   failures.

---

## 28. Concurrency tuning reshuffles failures rather than fixing them

Two complete bounded-phase runs, identical file set, only the worker count
differing:

```
6 workers   19 of 60 files failed
4 workers   21 of 60 files failed
```

The sets are NOT the same failures:

- fixed by dropping to 4: `clear-slash-command`, `compact-summary`,
  `per-group-capability-wake-from-zero`
- **newly broken at 4**: `image-attachment`, `redis-acl-isolation`,
  `search-slash-command`, `specialists-list`, `tool-job`
- failed at both: **16 files**

**Retraction.** §27's "4 workers is the knee" was based on a controlled
comparison of four files that all failed at 6 and all passed at 4. That was a
lucky sample, not a threshold. Concurrency changes *which* files lose the race,
not how many. Do not tune the worker count expecting fewer failures.

### The 16 consistent failures split cleanly in two

**9 were revived by the kind-context fix (1763074)** — `attachment-list`,
`export`, `group-secrets-ipc`, `inbound-message-persistence`,
`per-group-capability-scale-down`, `rate-limit-status`, `rate-limit`, `readyz`.
Before that fix they failed in ~2s against a cluster that did not exist, so they
have never actually run here. Treat them as **untriaged**, not flaky: they may
have been broken for a long time behind a green-looking suite.

**7 are heavy files this session moved from serial into bounded** —
`credential-broker{,-authz,-live-reload}`, `credential-injection{,-istio}`,
`helm-chart`, `orchestrator`, `tool-selection-provenance`. Each performs
multiple installs. They fail at both 4 and 6 workers, so concurrency itself is
the differentiator, and they are now moved back to SERIAL_ONLY where they run
one at a time.

Phase split is now parallel=77, bounded=52, serial=16.

### Mistake 23: read a stale log as a fresh result

While checking the in-flight run I read `/tmp/full-serial.log` and reported a
complete serial result — but the serial phase had only just started and
truncated its log a second earlier. The content was the *previous* run's. Caught
by comparing file mtimes against the run's START timestamp. **When a runner
overwrites per-phase logs, check mtime before trusting content.**

---

## 29. Triage of the revived files: three are real, four are contention

Failure reasons for the 8 files that the kind-context fix revived and that fail
consistently in the bounded phase:

**Assertion failures — real behaviour, not timing:**

| file | assertion |
|---|---|
| `export` | `expected 0 to be greater than or equal to 1` — export produced nothing |
| `group-secrets-ipc` | response contains the string `"token"` |
| `per-group-capability-scale-down` | `Expected mcp-e2e-cap-short-… to be scaled to 0: expected 1 to be 0` |

**Infrastructure/timing — contention:**
`inbound-message-persistence` (90s test timeout), `readyz` (kubectl scale
failed), `rate-limit` (helm install failed), `rate-limit-status` (channel pod
not Ready). `attachment-list` did not fail in this run at all — churn.

### The group-secrets one is NOT a credential leak

Worth stating explicitly, because the assertion name invites the opposite
reading. The test makes two checks:

```ts
expect(respStr).not.toContain('test-token-value-ac1');  // the real secret — PASSES
expect(respStr).not.toContain('"token"');               // FAILS
```

The raw credential value is **not** leaked. What fails is the second, broader
check — and `"token"` is a legitimate *field name* in the catalog schema
(`credentialFields: [{ name: token, envVar: REPLICATE_API_TOKEN }]`), so a
response carrying catalog metadata contains that string with no value attached.

Most likely an over-strict assertion rather than a defect. Confirm against the
full response payload before changing either side — the truncated failure
message is not enough to be certain, and "possible credential leak" is exactly
the claim that should not be made on partial evidence.

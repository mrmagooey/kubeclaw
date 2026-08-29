# E2E test infrastructure — lessons learnt and next steps

Written 2026-08-29 at the end of a long session on e2e reliability and runtime.
Companion to [`INFRA_LOG.md`](./INFRA_LOG.md), which is the blow-by-blow
engineering log (29 sections, 23 recorded mistakes). This file is the summary a
new person should read first.

---

## 1. Where things actually stand

**Measured, complete run** (all three phases, healthy cluster):

| phase | files | duration | result |
|---|---|---|---|
| parallel | 77 | **153s** | 634 passed, **0 failed** |
| bounded | 60 | 1951s (32.5 min) | 19 files failed |
| serial | 8 | 925s (15.4 min) | 7 passed, 1 failed |
| **total** | **145** | **50.5 min** | |

A later run at 4 bounded workers: 58 min, 21 bounded failures. See §5.

**The 20-minute goal was not met and is not reachable by scheduling changes.**
The bounded phase alone is over 30 minutes. Every scheduling lever was measured
and none closes a 30-minute gap.

**What is genuinely good:** the parallel phase — 77 files, 634 tests, **153
seconds, zero failures**. That is a usable pre-commit suite today, and it exists
now because the work below fixed the things that made it unreliable.

---

## 2. The biggest find: a quarter of the suite was not running

**31 e2e files hard-coded the kubectl context `kind-kubeclaw-e2e-istio`** — a
cluster that exists only on a machine that ran the Istio kind setup. Everywhere
else they failed in ~2 seconds with `Kubernetes cluster unreachable`.

The suite looked fast and mostly-green because roughly a quarter of it was
testing nothing at all.

Fixing that (commit `1763074`) is why the suite got *slower*: those files started
doing real work. **Any timing in this repo's history from before that commit is
measuring a partly-hollow suite.**

It also invalidated an earlier conclusion of mine: six files that failed when
moved to the parallel phase were blamed on node capacity. They were exactly the
six kind-pinned files in that batch. Retracted in INFRA_LOG §16.

---

## 3. The second biggest find: the suite degrades itself

Every install creates 8 PVCs. Deleting the namespace releases the PVs but does
not reliably reclaim them, so `Released` PVs accumulate until the minikube
`storage-provisioner` crash-loops (observed: exit 255, **62 restarts**) and stops
binding new PVCs. Pods then sit `Pending` on
`unbound immediate PersistentVolumeClaims`, hooks time out, runs get killed
before teardown — leaking more PVs. Self-reinforcing.

Found with **466 Released PVs against 61 Bound**. Deleting them:

```
fresh install   85–119s (±30% spread)  →  49–54s (±5%)
```

**That ±30% spread was the noise floor** that made three separate optimisation
attempts unmeasurable. Two of them (`probes.fastStartup`, pod CPU limits) I built
and then reverted because they measured as noise — correctly, as it turned out,
but I could not have known until the cluster was healthy.

It also happens *within* one run: a single 50-minute run took PVs from 62 to 132.

**Mitigations shipped:** Released-PV sweep now runs at setup *and* teardown; the
global teardown was fixed to run at all (see §4); `storage.ephemeral` exists for
tests that can drop PVCs entirely.

---

## 4. Things that were silently broken for a long time

| what | effect |
|---|---|
| **Global teardown never ran.** `global-setup.ts` exported setup as `export default` and teardown as a *named* export; vitest only honours a named `teardown` alongside a named `setup`. | Port-forward cleanup, `helm uninstall` and namespace deletion had never executed. Verified with a sentinel file. |
| **Interrupted runs poisoned later runs.** Teardown killed the bash wrapper but not the `kubectl` child it spawned; the orphan kept holding port 16379. Setup's eviction killed only `head -1`, so with 2+ holders it never converged. | The ~1-in-4 whole-run stall. Now kills the process group and evicts every holder. |
| **Mock-LLM refcount erased live peers.** The new-server path reset the refcount file to `'0'`, wiping registrations of forks using the server; that fork then closed the shared server at teardown. | `mock-llm-toolcall` failing all 6 tests with `fetch failed`. |
| **`@kubernetes/client-node` on the channel's startup path.** ~19s to parse, reached through **five** separate static chains, one via a barrel value-re-export. | 19s on every channel pod start. Channel pods are low-privilege and should not hold a k8s client at all. |

---

## 5. Scheduling levers: all measured, none sufficient

| lever | result |
|---|---|
| more bounded workers (6→10) | **worse** — same files completed, more failures |
| fewer bounded workers (6→4) | 19 failures → **21**; fixed 3 files, broke 5 others |
| fewer still (→3) | fixes the worst files but throughput collapses |
| `probes.fastStartup` | measured as noise **three times**; the orchestrator is app-limited, not probe-limited |
| pod CPU limits | no measurable effect |
| bundling entrypoints | real (31.6s → 6.5s module load) but the bottleneck moved to pre-app phases |
| shared release + `helm upgrade` | **retired** — once installs dropped to 47s, 39 × 40s serial is *worse* than parallelised installs |

**Concurrency tuning reshuffles which files fail, not how many.** That is the
single most useful thing to know before touching the worker count again.

---

## 6. Lessons about method (the expensive ones)

These cost the most time. Full list of 23 in INFRA_LOG §3, §11, §22, §28.

1. **Never extrapolate a phase total from a partial run.** File costs span ~50×
   (11s to 460s), and files run in deterministic alphabetical order, so a
   time-boxed sample is systematically biased toward whatever sorts first. I
   reported ~12, ~19 and ~31 minutes for phases this way; the real numbers came
   only from a complete detached run.
2. **A guard that has never been observed failing is not a guard.** The
   architecture fitness test was written against `dist/`, went vacuous the moment
   bundling made that one file, and then — repointed at `src/` — *still* could
   not fail, because its regex required `from` on the same line as `import` and
   this codebase writes multi-line imports. Both were caught only because the
   red/green check refused to go red.
3. **Verify a `--set`/config change actually took effect.** Helm accepts unknown
   `--set` paths silently. Two experiments produced flattering null results from
   paths that did nothing (`channels.http.resources` instead of
   `channelPod.resources`).
4. **Measure on a clean cluster, and check before believing.** A "catastrophic
   regression" (155s vs 91s) was four profiling namespaces I had left running.
5. **zsh does not word-split unquoted variables.** `for f in $LIST` iterated
   once over one long word, the loop body never ran, and the empty output read
   as a decisive negative ("0 of 19 files are safe"). A loop that produces *no*
   output at all is broken, not a result.
6. **Check log freshness when a runner overwrites per-phase logs.** I reported a
   complete serial result that was the previous run's, read a second after the
   new phase truncated the file.
7. **Do not run isolation triage while another run is active.** Contention is
   the variable being tested.
8. **Never run `prettier` over `e2e/`.** It has never been formatted; one run
   turned a 2-lines-per-file change into 2857 insertions across 35 files. `npm
   run format` is scoped to `src/**` for this reason.
9. **Scripted bulk edits need a syntax guard *and* a semantic one.** An import
   inserted after "the last line starting with `import`" landed inside an
   embedded Python heredoc (`import sqlite3, sys, os`). The file still parsed;
   it failed at runtime with `ReferenceError`.
10. **Do not claim a security finding from a truncated failure message.** See §7.

---

## 7. Test debt uncovered (tests that drifted from shipped behaviour)

Because ~25 files had not run for months, several had silently fallen out of
agreement with the product.

**`group-secrets-ipc` — FIXED.** Asserted `not.toContain('"token"')`, commented
as "verify no token field leaks". But `replicate`'s credential field is literally
*named* `token`, and Story 73 deliberately added `fields_present` ("key names
only — never values"). The check that mattered — that the raw value
`test-token-value-ac1` is absent — passed the whole time. **No credential was
ever leaked.** I captured the full payload before changing anything, because
"possible credential leak" is not a call to make from a truncated assertion
message.

**`export` — ROOT-CAUSED, not yet fixed.** Its comment claims the
`conversation_history` row "is written synchronously… even if the LLM doesn't
respond". False. Channel logs show:

```
Group registered → HTTP message stored → Processing messages →
DirectLLMRunner: API error: 401 Incorrect API key provided: no-key →
Agent error → Scheduling retry with backoff
```

`runAgent` fails before appending, so history stays empty. Two hypotheses were
tested and discarded first: timing (20s wait changed nothing) and the missing
`@Andy` trigger (posting with the trigger also produced nothing).

**`phase-3-hook-capability` — 2 tests, UNRESOLVED.** Deterministic in isolation.
Originally written up as a security-relevant `tool.post` fail-open; that framing
was **retracted** after tracing `docs/HOOKS.md` → `parseHookResponse` →
`callHook` → `dispatchPostToolHooks` and finding all four correct. Suspect the
e2e fixtures, not the product.

---

## 8. Proposed next steps, in priority order

### A. Decide the scope question (needs a human)

20 minutes is not reachable for the full suite. Three honest options:

1. **Fast subset for routine use** — adopt the parallel phase (153s, 634 tests,
   zero failures) as the pre-commit suite; full suite pre-merge or nightly.
   *Cheapest, available today.*
2. **Reduce what each heavy file installs** — most deploy the whole stack
   (orchestrator + Redis + channel) to exercise one component. A `--set`
   profile that installs only what a test needs would cut the ~47s install
   materially. *Largest real win; touches ~50 files.*
3. **Accept ~50 min** for the full suite and spend the effort on correctness
   instead.

### B. Finish the per-file triage (no decision needed)

Each fix is permanent and independent of option A.

- [ ] `export` — wire to the in-cluster mock LLM. Pattern already exists in
      `phase-3-hook-capability` / `cancel-command` / `orchestrator-metrics`:
      `secrets.openaiBaseUrl=http://kubeclaw-mock-llm.<ns>.svc:11434/v1`. Note
      those tests also disable the channel egress NetworkPolicy, since the mock
      is not a kubeclaw-role pod.
- [ ] `per-group-capability-scale-down` — asserts a deployment scales to 0 and
      it stays at 1. Not yet investigated.
- [ ] `phase-3-hook-capability` — start at the fixtures, not the dispatcher.
- [ ] The 4 contention-only failures (`inbound-message-persistence`, `readyz`,
      `rate-limit`, `rate-limit-status`) — likely resolve once B's install cost
      drops, so do them last.

### C. Product questions this surfaced (not test bugs)

- [ ] **A user's message is dropped from `conversation_history` when the LLM
      errors.** The retry queue means it is not lost permanently, but it is
      absent from history until a turn succeeds. Deliberate?
- [ ] Three pods are in `CrashLoopBackOff` in the live installs:
      `kubeclaw/kubeclaw-credential-broker`,
      `kubeclaw-live/kubeclaw-cap-{database,filesystem}`.

### D. Hygiene that should be automated

- [ ] The Released-PV sweep exists in e2e setup/teardown but nothing protects a
      developer running `helm install` by hand. A cron or a `make` target would
      stop the spiral recurring.
- [ ] `storage.ephemeral=true` is wired into the chart but **no test uses it**.
      Only ~8 of the 19 failing files qualify (a file qualifies only if it never
      restarts a pod, never scales, and never asserts persistence) — verify each
      individually; `per-group-capability-wake-from-zero` looks safe to a regex
      but scales to zero through the orchestrator.

---

## 9. Guards now in place

These encode the invariants above so they cannot silently regress. All verified
red/green — each was observed *failing* before being trusted.

| guard | protects |
|---|---|
| `e2e/serial-phase-membership.test.ts` | lock-takers never reach the unbounded parallel phase; `BOUNDED ⊆ DESTRUCTIVE`; no two BOUNDED files share a namespace |
| `e2e/syntax.test.ts` | every e2e file parses; helper imports are real top-level imports, not text inside a string |
| `src/channel-startup-graph.test.ts` | the channel never statically imports `@kubernetes/client-node` |

---

## 10. Read next

- [`INFRA_LOG.md`](./INFRA_LOG.md) — full engineering log, including all 23
  recorded mistakes with the evidence that produced them.
- Memory: `e2e-cluster-hygiene`, `e2e-infra-log-pointer`,
  `hook-tool-post-fail-open`, `e2e-sqlite-seeding-clobber`.

---

## 11. Addendum (2026-08-29, later): `export` root-caused to a product question

`export` AC2 is now understood end to end.

**Fixed:** the test hit the real OpenAI API with key `no-key`, got a 401, and
`runAgent` failed before writing history — so `/export` was empty. It now uses
the in-cluster mock LLM (`e2e/manifests/mock-llm.yaml` + `secrets.openaiBaseUrl`
+ `networkPolicy.enabled=false`). Verified from inside the channel pod:
`OPENAI_BASE_URL` resolves to the mock service and `GET /v1/models` → **HTTP
200**. History is now populated.

**Remaining — a product question, not a test bug.** The assertion expects the
user's raw text (`Hello from e2e test`); what is stored and exported is the
XML-wrapped prompt:

```
<messages>\n<message sender="alice" timestamp="...">Hello from e2e test</message>...
```

`stripContextHeader` (src/runtime/direct-llm-runner.ts) already strips the
`<context ... />` header before persisting, with the rationale that ephemeral
LLM-formatting "should not pollute history". The same argument applies to the
`<messages>` wrapper, which is *not* stripped.

So `/export` — a user-facing "download your conversation history" feature —
returns internal LLM formatting rather than what the user typed. **Decide which
side is wrong before changing either.** Relaxing the assertion to match would
bake in the current behaviour; stripping the wrapper changes what every history
consumer sees.

### Method note: check the right occurrence when verifying a `--set`

While verifying this I grepped the rendered chart for `OPENAI_BASE_URL`, saw
`http://api.openai.com/v1`, and concluded the `--set` was a silent no-op — the
fourth such no-op this session, so it was a plausible reading. It was wrong: the
channel pod reads that variable via `secretKeyRef`, so the effective value lives
in the rendered **Secret** (`openai-base-url`), and the inline string I found
belonged to an unrelated template section. Grep the consumer, not the first
match.

---

## 12. `per-group-capability-scale-down` — partial triage (unresolved)

Deterministic in isolation: **1 failed / 3 passed, 325s**. The failing case is
AC2+AC4 — the deployment with `scaleDownAfterIdleSeconds: 86400` **was scaled to
0** when it should have been retained (`expected 0 to be 1`). The short-TTL case
(60s) correctly scales to 0, so both deployments end up at 0.

For the sweeper to scale the long-TTL instance it must have seen an effective
threshold ≤ 70s (the seeded idle age), or `lastUsedAt === null` (which yields
`Infinity` and always scales).

### Ruled out

- **Unit mismatch.** `sweepIdleInstances` uses `Math.floor(Date.now()/1000)` and
  the test seeds `Math.floor(Date.now()/1000) - 70`. Both seconds.
- **`gcGroup`.** It *deletes* by label rather than scaling, so it cannot produce
  `replicas=0`.
- **Missing spec.** A spec not found (`!spec`) or non-`group` scope would
  `continue`, leaving replicas at 1 — the opposite of what is observed.
- **Default threshold.** `spec.scaleDownAfterIdleSeconds ?? 600` — even the
  fallback (600) exceeds the 70s idle age, so it would retain.

### Found on the way: a real bug in the test's seed SQL

The per-instance INSERT misaligns columns and values:

```
columns: (group_folder, capability_name, group_hash, deployment_name, service_name, ...)
values:  (grp,          cap,             dep,        dep,             grphash,     ...)
```

`group_hash` receives the deployment name and `service_name` receives the group
hash. `deployment_name`, `current_replicas` and `last_used_at` all land
correctly, so **this does not obviously explain the failure** — the sweeper keys
off `deploymentName` and `capabilityName`. Fix it regardless, but do not assume
it is the cause.

### Next step

Read the orchestrator's own sweep logs (`per_group_capability_scale_down`) to
see which threshold it applied. An attempt to inject that probe produced invalid
TypeScript (the snippet landed inside the `it(...)` argument list) — the trap
restored the file, but budget ~6 minutes per attempt: this file scales the
orchestrator to zero, seeds SQLite via a helper Job, restarts, and waits a full
60s sweep cycle.

### 12a. `per-group-capability-scale-down` — narrowed to a DB/cluster divergence

Measured **in a single run** (an earlier cross-run comparison of these two
numbers was invalid — this file is nondeterministic, 1–2 failures per run at the
same commit):

```
cluster:  short=1  long=0     <- the WRONG deployment is at zero
db:       short=0  long=1     <- correct bookkeeping
```

Both come from the same `inst` inside `sweepIdleInstances`:

```ts
await args.client.patchDeploymentReplicas(ns, inst.deploymentName, 0);
setReplicas(inst.groupFolder, inst.capabilityName, 0);
```

The DB row that moved to 0 is `mcp-e2e-cap-short-…`, and the orchestrator logged
`per_group_capability_scale_down capability=e2e-cap-short`. So the sweeper chose
the short instance correctly and its TTL logic is right.

**Ruled out:**
- Sweeper TTL logic — the log shows only ONE scale_down event, for the short
  capability. The 86400s instance was correctly skipped.
- Seed SQL — the DB dump shows both rows with the correct `deployment_name`.
  (The column/value misalignment found earlier is a genuine defect and is fixed,
  but it is **not** the cause.)
- `patchDeploymentReplicas` — uses `name` consistently for the path parameter
  and the body metadata.
- Deployment naming — `deploymentName(CAP_SHORT, idleHash)` matches the DB rows
  and the created stubs exactly.
- Stub creation — a probe confirms **both** deployments are at `replicas=1`
  immediately after creation.

**What is left:** something between the successful patch and the assertion moves
the replica counts. The per-group reconciler runs on the same lifecycle timer
(`periodicReconcileMs: 300000`, `sweepIntervalMs: 60000`) and is the obvious
suspect — it could reconcile the short deployment back to 1 and take the long
one to 0 independently.

**Next:** watch the Deployments' events/managedFields across the sweep window to
see which controller writes each change. This is product debugging rather than
test-infra work; the test may be reporting a real defect.

### Method note

Four successive hypotheses on this one file were wrong: "sweeper ignores the
TTL", "seed SQL misalignment", "deployment names swapped", "the test's reader is
wrong". Each looked convincing from code reading. The DB dump and the
orchestrator log settled in one attempt what three rounds of reading could not —
**and one of those wrong turns came from comparing two probes taken in different
runs of a nondeterministic test.**

### 12b. Narrowed further: the orchestrator never writes either Deployment

`managedFields` after the sweep, same run:

```
mcp-e2e-cap-short-…  replicas=1  writers=kubectl-client-side-apply | kube-controller-manager
mcp-e2e-cap-long-…   replicas=0  writers=kubectl-client-side-apply | kube-controller-manager
```

**Neither object carries a write from the orchestrator's Kubernetes client** —
only the test's `kubectl apply` and `kube-controller-manager`. Yet the DB row was
updated to 0 and the orchestrator logged `per_group_capability_scale_down`, so
`patchDeploymentReplicas` returned **without throwing**:

```ts
await args.client.patchDeploymentReplicas(ns, inst.deploymentName, 0); // no throw
setReplicas(inst.groupFolder, inst.capabilityName, 0);                 // therefore runs
```

Two readings, both worth checking:

1. **The scale write silently no-ops.** `replaceNamespacedDeploymentScale` may
   be succeeding against a stale or different resourceVersion, or the RBAC patch
   this test applies grants the verb without the write landing. If so, the
   sweeper reports success while changing nothing — a **real defect**, and one
   that would be invisible in production except as capabilities that never
   actually scale down.
2. **Something else set the long Deployment to 0**, and the short one was never
   scaled at all. `kube-controller-manager` wrote long at 15:33:18 and short at
   15:33:46, but that manager routinely touches Deployments, so the attribution
   is not conclusive on its own.

**Do not conclude from `managedFields` alone** — scale-subresource writes are not
always attributed to a distinct manager. The decisive next step is to watch the
API server's view directly: `kubectl get deployment <name> -w -o jsonpath` across
the sweep window, or enable audit logging, and see the exact transition and its
requester.

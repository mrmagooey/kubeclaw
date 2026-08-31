# Writing e2e tests

Rules distilled from stabilising this suite (2026-08-29/30), where failures went
11 → 0 across five full runs. **Every rule below is here because breaking it
caused a real failure**, usually one that looked like flakiness. Historical
narrative lives in `INFRA_LOG.md`; this file is the checklist.

## Running

```bash
npx vitest run --config vitest.e2e.config.ts e2e/<file>.test.ts   # one file: seconds-to-minutes
npm run test:e2e:3phase                                           # everything: ~76 min
```

**One e2e run at a time.** All runs share one minikube and one `kubeclaw` helm
release; two concurrent runs fight over it and corrupt each other's results.
Sweep first: orphan port-forwards, Released PVs, leftover `kubeclaw-e2e-*`
namespaces.

**A green single-file run does not prove a load-dependent fix.** Several bugs
here failed only in a full phase and passed in isolation every time. That is
what "flaky" usually means.

## Phase membership — `vitest.e2e.config.ts`

| phase | concurrency | for |
|---|---|---|
| parallel | full | non-destructive files only |
| bounded | 2 workers | destructive, tolerates a neighbour |
| serial | 1 file at a time | destructive, tolerates nothing |

`SERIAL_ONLY = DESTRUCTIVE.filter(f => !BOUNDED.includes(f))`. If your file
helm-installs, creates a namespace, restarts a pod or scales a Deployment, it
belongs in `DESTRUCTIVE` — never in the parallel set. `e2e/phase-coverage.test.ts`
enforces that every phase is reachable from a committed npm script.

## Timing

**A hook budget must exceed the operations it contains.** This caused three
suite collapses. `afterAll` with a 60s budget wrapping a
`kubectl delete namespace --timeout=60s` plus an unbounded `helm uninstall`
cannot pass under load even in principle.

**Never sleep a guessed interval for async propagation — poll.** A fixed
`sleep(65_000)` for a kubelet ConfigMap→volume sync sat exactly on kubelet's
~60s sync period plus cache TTL. Polling is also faster in the common case.

**Don't assert tighter than the wait that feeds it.** One test waited 15s for a
reply then asserted the elapsed time was under 2s.

## Probes

**A probe returns data or throws.** Never `allowFailure: true`, `|| 0`, or
`isNaN(n) ? 0 : n` on anything you assert on. A failed measurement that maps
onto a legitimate value produces a *convincing* failure about the wrong thing:
this suite once accused the product of data loss because an exec into a
terminating pod returned nothing and parsed to 0.

**Know your probe's visibility.** Two probes over the same DB disagree by
design: `grep` on the raw SQLite file matches uncommitted pages, while a real
`SELECT` sees only committed rows. The grep can report "present" moments before
the row is queryable.

**Put retries in the shared helper, not the call site.** Fixing a pod-restart
race in one test moved the identical failure to the next caller, twice.

## Kubernetes

**Select a Ready pod, and re-select on every attempt.** `.items[0]` can be the
terminating pod after a rollout. A pod Ready at selection can lose its container
before `kubectl exec` lands — re-select inside the retry loop.

**Image tags: never `:latest` for a locally-built image.** Kubernetes defaults
`imagePullPolicy` to `Always` for `:latest` and `IfNotPresent` for anything
else, so `:latest` makes the kubelet try to pull from a registry and fail with
`pull access denied` even when the image is present locally.

**Reuse the image `global-setup` already built inside minikube's daemon**
(`docker tag`, not a rebuild). Building a second copy on the host daemon and
`minikube image load`ing it once overran a 300s hook budget.

**Retry transient control-plane errors** (`etcdserver:`, `request timed out`,
`connection refused`, TLS/i-o timeouts) around `helm upgrade --install` — it is
idempotent. Match only known-transient signatures so real chart errors fail
fast. `e2e/lib/per-test-cluster.ts` does this; ~44 files that inline their own
install still do not.

## State isolation

**Redis streams are global.** `getSpawnToolPodStream()` is the hardcoded
constant `kubeclaw:spawn-tool-pod` with no namespacing, and the deployed
orchestrator watches it on the same Redis. Plain XREAD is a broadcast, so the
pod consumes your test traffic. Use a dedicated Redis DB index.

**Never seed SQLite into a running orchestrator.** `src/db.ts` is sql.js
(in-memory; whole-file export on save) and the capability health probe calls
`saveDatabase()` every 30s, so the pod flushes its own seed-unaware copy over
your write. Scale the Deployment to 0, seed via a short-lived helper pod on the
same PVC, then scale back up. See `tool-selection-sweep.test.ts`.

## Collection time vs runtime

`describe` bodies **and** module scope run during collection, **before** any
`beforeAll`. So this is always false and the suite can never run:

```ts
const up = redisAvailable();          // reflects a beforeAll connection
describe.skipIf(!up)(...)             // => always skipped, forever
```

Use a collection-time-safe gate (`redisConfigured()`, backed by an env var
`global-setup` sets). Enforced by `e2e/collection-time-gates.test.ts`.

## Cleanup — teardown must run even when the tests skip

`afterAll` must `helm uninstall` **and** `kubectl delete namespace`. Deleting
only the namespace leaves anything applied outside helm; uninstalling only the
release leaves the namespace.

**Skipped tests still leak.** Three files currently install before their skip
gate and leave a release plus a namespace behind on every run
(`history-delete`, `helm-upgrade-preserves-data`, and `history-purge`, which has
no teardown at all). Leaked PVs accumulate: 466 of them once crash-looped the
storage provisioner and left every pod Pending.

## Also enforced by static guards (fast unit suite, milliseconds)

- `import-resolution` — every relative import must resolve. A dynamic
  `await import('../src/channels/irc.js')` of a deleted module failed every run
  for two months; it fails at run time, not type-check time.
- `port-allocation` — claim a unique **host** port ≥ 11000 (container ports like
  4080/6379 are legitimately shared).
- `label-selectors` — selectors must match labels that exist in the chart.
- `phase-coverage`, `collection-time-gates` — as above.

**Red-green verify any new guard.** Three guards here were vacuous on the first
attempt — one matched the import specifiers quoted in its own doc comment.

## Log your skip reason

A skip with no stated reason is indistinguishable from a `beforeAll` collapse
(vitest reports a thrown `beforeAll`'s tests as "skipped"). Four files computed
a `skipReason` and never printed it. When reading results, check `Failed Suites`
separately from failed tests, and check the executed count — "0 failed" with
tests quietly not running is not a pass.

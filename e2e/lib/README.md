# e2e/lib — shared test helpers

This directory holds the helpers that e2e test files should import instead of
re-implementing. As of this writing, 196 files in `e2e/*.test.ts` total
~84k lines against ~2.6k lines here — most of that duplication is three
things copy-pasted with minor variable renames: a `kubectl port-forward`
launcher, a `while (Date.now() < deadline)` polling loop, and a `helm
upgrade --install` preamble. This doc says which helper covers which, and
how to migrate one more file.

## What exists

### `port-forward.ts` — `startPortForward()`

```ts
export interface PortForwardOpts {
  namespace: string;
  target: string; // 'svc/kubeclaw-channel-http' or 'pod/<name>'
  localPort: number;
  remotePort: number;
  context?: string; // kubectl --context; omit for current context
  reconnect?: boolean; // bash while-loop wrapper; survives the target pod restarting
  reconnectDelaySec?: number;
  freePortFirst?: boolean; // fuser -k <port>/tcp before forwarding
  probe?: () => Promise<boolean>; // custom readiness check; default is a raw TCP connect
  probeTimeoutMs?: number;
  probeIntervalMs?: number;
  quiet?: boolean; // default true — swallow the child's stdio
}

startPortForward(opts: PortForwardOpts): Promise<{ proc: ChildProcess; stop(): void }>
```

Also exports `waitForPortOpen(port, timeoutMs?, host?)` and `freePort(port)`
standalone, if a caller wants the readiness probe or port cleanup without
the full spawn.

Use when a test needs to reach a pod/service over `kubectl port-forward`.
Covers both shapes seen in the wild:
- a single process the caller kills on teardown (most callers — see
  `e2e/lib/per-test-cluster.ts`'s internal usage), and
- `reconnect: true`, which keeps re-launching the forward if the target pod
  is replaced mid-test (rollouts, helm upgrades) — see
  `help-slash-command.test.ts`.

### `setup.ts` — `waitFor()`

```ts
export async function waitFor(
  condition: () => boolean | Promise<boolean>,
  timeoutMs?: number, // default 3000
  intervalMs?: number, // default 50
): Promise<void>
```

The generic "poll until true or throw" primitive. It's a vitest `setupFile`
(registered in `vitest.e2e.config.ts`), so it's always loaded, but you still
need `import { waitFor } from './setup.js'` in each file that wants it —
`setupFiles` only runs the top-level hooks, it doesn't inject exports.

If your file has a local `waitUntil`/`waitFor` that loops on
`Date.now() < deadline`, delete it and import this one instead. The one
wrinkle: most local copies take a `label` argument for a nicer timeout
error message (`waitUntil(fn, timeoutMs, label, intervalMs)`); `waitFor`
doesn't have that parameter — drop the label when migrating. That changes
the *text* of a timeout error, never a test's assertions or skip-gating.

### `per-test-cluster.ts` — `setupTestCluster()` / `preCreateHelmNamespace()`

`setupTestCluster(opts): Promise<ClusterHandle>` already existed — it owns
the full "install kubeclaw into an isolated namespace, wait for readiness,
port-forward it" lifecycle (built on `startPortForward` internally as of
this pass). Use it for **new** tests that want a from-scratch namespace on
the default kubectl context. It is not (yet) a drop-in replacement for
existing hand-rolled installs — see the caveat below.

`preCreateHelmNamespace(namespace, releaseName, context?)` is new: it's the
"create namespace, label it `app.kubernetes.io/managed-by=Helm`, annotate it
with `meta.helm.sh/release-name`/`release-namespace`" three-command dance
that several files run before `helm upgrade --install` so the chart's
`namespace.yaml` can PATCH instead of erroring on ownership metadata. Best
effort (mirrors the original call sites, which never checked exit status).

## The caveat on `helm upgrade --install` duplication

41 files shell out to `helm upgrade --install` directly. This is **not**
safe to mechanically collapse into `setupTestCluster` for most of them,
because two incompatible test-harness conventions coexist in this repo:

1. **`setupTestCluster` convention** (10 files): a global file lock
   serializes cluster access, always does a fresh install on the *current*
   kubectl context, uses `image.tag` default (`latest`).
2. **Shared-cluster convention** (35 files, grep `KUBECLAW_SKIP_HELM_INSTALL`):
   multiple test files install into different namespaces on the *same*
   cluster concurrently, with an env-var escape hatch to skip re-installing
   when the cluster is already in the right state. Several of these also
   target a different kubectl context (`kind-kubeclaw-e2e-istio`, not
   `minikube`) and a different image tag (`e2e-test`, not `latest`).

Forcing a file from bucket 2 onto `setupTestCluster` would silently change
which cluster/context/image it tests against, or drop its
`KUBECLAW_SKIP_HELM_INSTALL` parallel-safety — a real behavior change, not
a refactor. That's why this pass only extracted the one sub-block that's
byte-identical across both conventions (`preCreateHelmNamespace`) instead of
forcing a bigger merge. If you want to actually collapse bucket 2, that's a
separate, larger design task (probably: extend `ClusterOpts` with
`context`/`imageTag`/`skipInstall` fields) — don't do it file-by-file without
reading the target file's context/image-tag/skip-install usage first.

## Migrating one more file — mechanical steps

For a file with its own `waitUntil`/`startPortForward`:

1. `grep -n "function wait\|function startPortForward" <file>` to find what
   it has.
2. If it has a generic `waitUntil(fn, timeout, label?, interval?)`: delete
   it, `import { waitFor } from './setup.js'`, and change call sites to
   `waitFor(fn, timeout, interval)` (drop the label argument).
3. If it hand-rolls a port-forward (`spawn('kubectl', [...'port-forward'...])`
   or a bash `while true; do kubectl port-forward ...; done` wrapper):
   delete the local `waitForPortForward`/`startPortForward` pair,
   `import { startPortForward, type PortForwardHandle } from './lib/port-forward.js'`,
   replace the `ChildProcess | null` variable with a `PortForwardHandle | null`,
   and call `startPortForward({ namespace, target, localPort, remotePort,
   context?, reconnect?: <true if it used a bash while-loop>, probe?: <if it
   probed with an authenticated fetch instead of a bare TCP connect> })`.
   Replace `.kill()` calls with `.stop()`.
4. If it does the `delete namespace → wait --for=delete → create namespace →
   label → annotate` dance verbatim: replace the create/label/annotate part
   with `preCreateHelmNamespace(namespace, releaseName, context?)` (keep the
   delete+wait — that varies by file and isn't inside the helper).
5. Re-run `npx tsc --noEmit` against the file (see below — the root
   `tsconfig.json` excludes `e2e/`, so you need an ad-hoc check) and read the
   diff. Do **not** run the file — this repo's e2e suite needs a live
   minikube cluster.

There is no `e2e`-scoped `tsc` script in `package.json`. To typecheck e2e
files without installing one, build a throwaway tsconfig pointing at
`e2e/**/*.ts` with `types: ["node"]` plus a reference to
`node_modules/vitest/globals.d.ts` for the `describe`/`it`/`expect` globals,
and run `tsc --noEmit -p <that file>`. (`vitest/globals` isn't resolvable
via the `types` compiler option directly — it's a flat `.d.ts` file, not an
`@types` package — hence the reference-file workaround.)

## Remaining counts (after this pass)

Measured with the greps below against `e2e/*.test.ts`:

- Files still spawning their own `kubectl port-forward` child process
  directly (not via `startPortForward`): **34** (down from the ~88 that
  mention "port-forward" in some form — that raw count includes comments,
  `pkill` safety nets, and files that never actually spawn one).
- Files with a local `function wait*` polling helper: **69** total; of
  those, **16** now import `waitFor` from `./setup.js` (12 newly migrated
  in this pass) and the rest still hand-roll a poller — some are the
  generic `waitUntil` shape (safe find-replace per the steps above), others
  are bespoke `waitForPod`/`waitForJob`/`waitForDeployment` wrappers with a
  kubectl call baked in (still worth extracting into `wait*` composed on top
  of `waitFor`, but that's a per-function judgment call, not mechanical).
- Files shelling out to `helm upgrade`/`install` directly: **32** (see the
  caveat above for why most of these aren't a `setupTestCluster` migration).
- Files importing anything from `./lib/`: **62** (up from 50).

Re-run to check progress:

```bash
grep -rl "port-forward" e2e/*.test.ts | xargs grep -l "spawn(" | wc -l   # hand-rolled port-forward
grep -rl "function wait" e2e/*.test.ts | xargs grep -L "waitFor.*from '\./setup" | wc -l  # local pollers
grep -rl "'helm'," e2e/*.test.ts | wc -l                                 # direct helm shell-out
grep -rl "from '\./lib/" e2e/*.test.ts | wc -l                           # already using lib/
```

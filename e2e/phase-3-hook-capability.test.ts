/**
 * E2E: 'hook' capability kind — Helm wiring + live dispatch behaviour.
 *
 * This is the outermost-interface test for the `kind: 'hook'` capability.
 *
 * IMPORTANT — Helm no longer renders a hook capability's Deployment/Service
 * directly. That was true when this file was first written, but
 * `fix(capabilities): wire CAPABILITIES_VALUES, delete static
 * capability-pods.yaml` (part of the "orchestrator is the single owner of
 * cluster capabilities" refactor) deleted the static per-capability
 * Deployment/Service template entirely. Declaring `capabilities.tool-guard...`
 * via `--set` (or values.yaml) no longer produces a `kubeclaw-capability-*`
 * or `kubeclaw-cap-*` resource from `helm template` — capability pods are now
 * created dynamically by the orchestrator against the live K8s API at
 * startup and on `install_capability`, which `helm template` cannot observe.
 *
 * The only Helm-visible trace of a declared `capabilities:` entry is the
 * `CAPABILITIES_VALUES` env var on the orchestrator Deployment (rendered by
 * `helm/kubeclaw/templates/orchestrator.yaml`): a JSON array of specs, one
 * per `capabilities:` map entry, with the map key injected as `name`. The
 * orchestrator ingests this env var as a one-shot startup sync
 * (`src/index.ts`, `CAPABILITIES_VALUES` block) and calls the SAME
 * `installCapability()` the admin shell's `install_capability` IPC path
 * calls — so a hook declared via Helm values IS persisted, discoverable, and
 * dispatched to, exactly like one registered via the admin shell.
 * docs/HOOKS.md and the comment above `capabilities:` in
 * helm/kubeclaw/values.yaml have been updated to describe this; this comment
 * just explains why the helm-template suite below asserts against
 * CAPABILITIES_VALUES instead of a rendered pod, which is the only mechanism
 * `helm template` can still observe.
 *
 * The cluster-gated suite still installs hooks via the `install_capability`
 * Redis IPC path (mirroring the admin shell), not Helm values — that
 * remains a valid, independent way to register a capability and needs no
 * Helm chart install/upgrade per scenario.
 *
 * The wire contract (HookRequest/HookResponse, parseHookResponse) is covered
 * by src/hooks/types.test.ts. Dispatch ordering, the chain budget, and
 * failure-policy resolution are covered by src/hooks/dispatcher.test.ts. The
 * call sites around the tool-call loop are covered by
 * src/runtime/direct-llm-runner.test.ts. This file adds outermost-interface
 * coverage those unit tests cannot: live mutate-chain propagation, the
 * tool.pre vs tool.post shape of fail-closed, and the default scope rule
 * excluding an in-process tool from ever reaching a hook's HTTP endpoint.
 */
import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { spawn, spawnSync, type ChildProcess } from 'child_process';
import { join } from 'node:path';
import { isKubernetesAvailable } from './setup.js';
import {
  setupTestCluster,
  type ClusterHandle,
} from './lib/per-test-cluster.js';

const CHART_DIR = './helm/kubeclaw';
const hasHelm =
  spawnSync('helm', ['version'], { encoding: 'utf8' }).status === 0;

// Base render flags — keep secrets valid so the chart renders cleanly.
function render(extraArgs: string[] = []): string {
  const args = [
    'template',
    'hook-e2e',
    CHART_DIR,
    '--set',
    'secrets.anthropicApiKey=test',
    '--set',
    'redis.password=test',
    ...extraArgs,
  ];
  const result = spawnSync('helm', args, { encoding: 'utf8' });
  expect(result.status, result.stderr).toBe(0);
  return result.stdout;
}

/** Extract the JSON array from the orchestrator Deployment's CAPABILITIES_VALUES env var. */
function capabilitiesValues(rendered: string): unknown[] {
  const m = rendered.match(/name: CAPABILITIES_VALUES\s*\n\s*value: "(.*)"/);
  if (!m) return [];
  // Helm double-quotes and backslash-escapes the JSON string for YAML.
  const unescaped = m[1].replace(/\\"/g, '"').replace(/\\\\/g, '\\');
  return JSON.parse(unescaped) as unknown[];
}

describe.skipIf(!hasHelm)('hook capability — helm template e2e', () => {
  beforeAll(() => {
    // The suite is helm-only; the cluster availability check just records
    // whether a live cluster is present (used by the cluster-gated suite
    // further down this file).
    void isKubernetesAvailable();
  });

  it("wires a declared hook capability into the orchestrator Deployment's CAPABILITIES_VALUES", () => {
    const out = render([
      '--set',
      'capabilities.tool-guard.kind=hook',
      '--set',
      'capabilities.tool-guard.image=kubeclaw-test-hook-deny:latest',
      '--set',
      'capabilities.tool-guard.hookPoints[0]=tool.pre',
    ]);

    const caps = capabilitiesValues(out) as Array<Record<string, unknown>>;
    const spec = caps.find((c) => c.name === 'tool-guard');
    expect(
      spec,
      'CAPABILITIES_VALUES must carry the declared hook',
    ).toBeDefined();
    expect(spec).toMatchObject({
      name: 'tool-guard',
      kind: 'hook',
      image: 'kubeclaw-test-hook-deny:latest',
      hookPoints: ['tool.pre'],
    });
  });

  it('does not include an undeclared hook capability in CAPABILITIES_VALUES', () => {
    const out = render();
    const caps = capabilitiesValues(out) as Array<Record<string, unknown>>;
    expect(caps.find((c) => c.name === 'tool-guard')).toBeUndefined();
    expect(caps.find((c) => c.kind === 'hook')).toBeUndefined();
  });

  it('renders the kubeclaw-channel-policy egress rule allowing channel → capability traffic', () => {
    // Task 1's prerequisite fix: channel pods need an egress rule to reach
    // capability pods (mcp, rag, transcription, hook, …) on their declared
    // port. Without it, a channel pod's POST to a hook container would be
    // silently dropped by the NetworkPolicy regardless of the hook dispatcher
    // being correctly wired. This assertion is independent of how the
    // capability pod itself gets created (static template vs. orchestrator
    // dynamic apply) — the egress rule matches on the `kubeclaw/capability`
    // label either way.
    const out = render();
    expect(out).toMatch(
      /name: kubeclaw-channel-policy[\s\S]*?key: kubeclaw\/capability[\s\S]*?operator: Exists/,
    );
  });

  it('carries both tool.pre and tool.post through to CAPABILITIES_VALUES when both are declared', () => {
    const out = render([
      '--set',
      'capabilities.tool-guard.kind=hook',
      '--set',
      'capabilities.tool-guard.image=kubeclaw-test-hook-deny:latest',
      '--set',
      'capabilities.tool-guard.hookPoints[0]=tool.pre',
      '--set',
      'capabilities.tool-guard.hookPoints[1]=tool.post',
    ]);
    const caps = capabilitiesValues(out) as Array<Record<string, unknown>>;
    const spec = caps.find((c) => c.name === 'tool-guard');
    expect(spec?.hookPoints).toEqual(['tool.pre', 'tool.post']);
  });

  it('carries an explicit tools[] scope through to CAPABILITIES_VALUES', () => {
    const out = render([
      '--set',
      'capabilities.tool-guard.kind=hook',
      '--set',
      'capabilities.tool-guard.image=kubeclaw-test-hook-deny:latest',
      '--set',
      'capabilities.tool-guard.hookPoints[0]=tool.pre',
      '--set',
      'capabilities.tool-guard.tools[0]=search_web',
    ]);
    const caps = capabilitiesValues(out) as Array<Record<string, unknown>>;
    const spec = caps.find((c) => c.name === 'tool-guard');
    expect(spec?.tools).toEqual(['search_web']);
  });

  it('omits the tools field when scope is unspecified (default-scope wiring, not a maintained allowlist)', () => {
    // The default scope RULE (every tool that executes outside the channel
    // pod, plus execute_agent, minus approve_tool_credential) is
    // implemented and unit-tested by isHookableTool in src/hooks/types.ts —
    // this only asserts the Helm→spec wiring: omitting `tools` in values
    // must not synthesize an allowlist, or the rule would never engage.
    const out = render([
      '--set',
      'capabilities.tool-guard.kind=hook',
      '--set',
      'capabilities.tool-guard.image=kubeclaw-test-hook-deny:latest',
      '--set',
      'capabilities.tool-guard.hookPoints[0]=tool.pre',
    ]);
    const caps = capabilitiesValues(out) as Array<Record<string, unknown>>;
    const spec = caps.find((c) => c.name === 'tool-guard');
    expect(spec).toBeDefined();
    expect(spec).not.toHaveProperty('tools');
  });

  it('carries order and failurePolicy through to CAPABILITIES_VALUES', () => {
    const out = render([
      '--set',
      'capabilities.tool-guard.kind=hook',
      '--set',
      'capabilities.tool-guard.image=kubeclaw-test-hook-deny:latest',
      '--set',
      'capabilities.tool-guard.hookPoints[0]=tool.pre',
      '--set',
      'capabilities.tool-guard.order=1',
      '--set',
      'capabilities.tool-guard.failurePolicy=ignore',
    ]);
    const caps = capabilitiesValues(out) as Array<Record<string, unknown>>;
    const spec = caps.find((c) => c.name === 'tool-guard');
    expect(spec).toMatchObject({ order: 1, failurePolicy: 'ignore' });
  });
});

// ── Cluster-gated: live hook dispatch via a real channel pod ───────────────
//
// Uses the same isolated-namespace harness other live e2e suites use
// (e2e/lib/per-test-cluster.ts — see e2e/cancel-command.test.ts) instead of
// bridging in-cluster DNS from the host process: a fresh namespace gets its
// own kubeclaw release with a real HTTP channel pod and the in-cluster mock
// LLM (conformance/fixtures/mock-llm, deployed via e2e/manifests/mock-llm.yaml exactly
// as cancel-command.test.ts does). The channel pod and hook capability pods
// both run inside that same cluster and resolve each other through ordinary
// Kubernetes DNS.
//
// Hook capabilities are installed via the `install_capability` Redis IPC
// path (mirrors e2e/minikube-live-capabilities.test.ts and the admin shell).
// Each `it()` below installs and removes its OWN hook capability set rather
// than sharing one across the whole describe block — several scenarios
// register conflicting behaviour for the same tool name (search_web), and
// hooks from every installed capability fire together in one chain per
// point, so leaving an earlier scenario's hook registered would corrupt a
// later one's expected dispatch order.
//
// Proof reads the channel pod's own logs rather than the chat reply: the
// in-cluster mock LLM's default text reply (conformance/fixtures/mock-llm/server.mjs)
// is a static canned string, not an echo of the tool result, so neither a
// deny nor a mutate can be proven from the user-visible SSE text. Every
// decision src/hooks/dispatcher.ts records logs distinctly enough to prove
// each scenario:
//   - deny (tool.pre)              -> 'tool call denied by hook' + reason
//   - individual-hook failure      -> the reason embeds `failurePolicy is
//     (tool.pre or tool.post)         'fail'` and the specific hook name
//   - result withheld (tool.post)  -> 'tool result suppressed by failing hook'
// There is no log line for a *successful* mutate or allow at either point
// (only failures and denials are logged — see src/hooks/dispatcher.ts) — so
// a live proof of mutate has to make the mutation observable some other
// way. This file does it by chaining two hooks (see 'mutate propagation'
// below): the first hook mutates, the second reacts ONLY if it sees the
// mutated value, so the second hook's outcome is a strict function of
// whether the mutation reached it — reusing the very deny/suppressed-result
// log lines above as the observable.
const NAMESPACE = 'kubeclaw-e2e-hookdeny';
const HTTP_PORT = 14220;
const MOCK_LLM_CTRL_PORT = 14221;
const REDIS_LOCAL_PORT = 14222;
const HTTP_USER = 'e2euser';
const HTTP_PASS = 'e2epass';
const HTTP_BASE = `http://127.0.0.1:${HTTP_PORT}`;
const MOCK_LLM_CTRL_BASE = `http://127.0.0.1:${MOCK_LLM_CTRL_PORT}`;
const MANIFESTS_DIR = join(process.cwd(), 'e2e', 'manifests');

const HOOK_IMAGES = {
  deny: 'kubeclaw-test-hook-deny:latest',
  mutate: 'kubeclaw-test-hook-mutate:latest',
  inspect: 'kubeclaw-test-hook-inspect:latest',
  hang: 'kubeclaw-test-hook-hang:latest',
} as const;

const K8S_AVAILABLE = isKubernetesAvailable();

function basicAuth(user: string, pass: string): string {
  return 'Basic ' + Buffer.from(`${user}:${pass}`).toString('base64');
}

function kubectl(
  args: string[],
  opts: { timeout?: number; allowFailure?: boolean } = {},
): { ok: boolean; stdout: string; stderr: string } {
  const r = spawnSync('kubectl', ['-n', NAMESPACE, ...args], {
    encoding: 'utf8',
    stdio: 'pipe',
    timeout: opts.timeout ?? 30_000,
  });
  return {
    ok: r.status === 0,
    stdout: r.stdout ?? '',
    stderr: r.stderr ?? '',
  };
}

async function waitUntil(
  check: () => boolean,
  maxMs: number,
  intervalMs = 1000,
): Promise<boolean> {
  const deadline = Date.now() + maxMs;
  while (Date.now() < deadline) {
    if (check()) return true;
    await new Promise((r) => setTimeout(r, intervalMs));
  }
  return check();
}

async function waitForPortOpen(port: number, timeoutMs: number): Promise<void> {
  const { createConnection } = await import('net');
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const ok = await new Promise<boolean>((resolve) => {
      const socket = createConnection({ host: '127.0.0.1', port }, () => {
        socket.end();
        resolve(true);
      });
      socket.on('error', () => resolve(false));
      socket.setTimeout(2000, () => {
        socket.destroy();
        resolve(false);
      });
    });
    if (ok) return;
    await new Promise((r) => setTimeout(r, 500));
  }
  throw new Error(`Port ${port} not reachable after ${timeoutMs}ms`);
}

async function postMessage(text: string): Promise<number> {
  const res = await fetch(`${HTTP_BASE}/message`, {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
      Authorization: basicAuth(HTTP_USER, HTTP_PASS),
    },
    body: JSON.stringify({ text }),
  });
  return res.status;
}

async function queueToolCall(
  name: string,
  args: Record<string, unknown>,
): Promise<void> {
  await fetch(`${MOCK_LLM_CTRL_BASE}/control/queue-tool-call`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ name, arguments: args }),
  });
}

function channelLogsSince(checkpoint: string): string {
  return kubectl(
    ['logs', 'deployment/kubeclaw-channel-http', `--since-time=${checkpoint}`],
    { allowFailure: true },
  ).stdout;
}

function hookLogs(name: string): string {
  return kubectl(['logs', '-l', `app=kubeclaw-cap-${name}`], {
    allowFailure: true,
  }).stdout;
}

describe.skipIf(!K8S_AVAILABLE)(
  'hook capability — live cluster dispatch (cluster-gated)',
  () => {
    let clusterHandle: ClusterHandle | null = null;
    let mockLlmPortForward: ChildProcess | null = null;
    let redis: import('ioredis').Redis | null = null;

    beforeAll(
      async () => {
        // Build every hook test image directly into minikube's Docker daemon
        // — same technique global-setup.ts uses for the orchestrator/agent
        // images. Built once up front; individual `it()`s only install/
        // remove the *capability* (a fast Redis IPC round-trip), not the
        // image.
        for (const [label, image] of Object.entries(HOOK_IMAGES)) {
          const dir = label === 'deny' ? 'hook-deny' : `hook-${label}`;
          const build = spawnSync(
            'bash',
            [
              '-c',
              'eval $(minikube docker-env) && ' +
                `docker build -t ${image} e2e/test-containers/${dir}`,
            ],
            { stdio: 'pipe', timeout: 120_000 },
          );
          if (build.status !== 0) {
            throw new Error(
              `[hook e2e] image build failed for ${dir}:\n${build.stderr?.toString()}`,
            );
          }
        }

        clusterHandle = await setupTestCluster({
          namespace: NAMESPACE,
          httpChannel: {
            localPort: HTTP_PORT,
            users: `${HTTP_USER}:${HTTP_PASS}`,
          },
          redisLocalPort: REDIS_LOCAL_PORT,
          extraSet: [
            `secrets.openaiBaseUrl=http://kubeclaw-mock-llm.${NAMESPACE}.svc:11434/v1`,
            // The in-cluster mock LLM isn't a kubeclaw-role pod, so the default
            // channel egress NetworkPolicy would block channel→mock traffic —
            // same reason e2e/cancel-command.test.ts disables it for this class
            // of test. This also means the Task 1 channel→capability egress
            // rule (asserted by the render suite above) isn't exercised here;
            // that assertion covers it separately.
            'networkPolicy.enabled=false',
          ],
          quiet: true,
        });

        const appliedMockLlm = spawnSync(
          'kubectl',
          [
            'apply',
            '-f',
            join(MANIFESTS_DIR, 'mock-llm.yaml'),
            '-n',
            NAMESPACE,
          ],
          { encoding: 'utf8', stdio: 'pipe', timeout: 30_000 },
        );
        if (appliedMockLlm.status !== 0) {
          throw new Error(
            `Failed to apply mock-llm.yaml:\n${appliedMockLlm.stderr}`,
          );
        }

        const mockLlmReady = await waitUntil(
          () =>
            kubectl(
              [
                'get',
                'pod',
                '-l',
                'app=kubeclaw-mock-llm',
                '-o',
                'jsonpath={.items[0].status.phase}',
              ],
              { allowFailure: true },
            ).stdout.trim() === 'Running',
          60_000,
          2000,
        );
        if (!mockLlmReady) {
          throw new Error(
            'Mock LLM pod did not reach Running state within 60s',
          );
        }

        // Wrapped in a restart loop (mirrors e2e/global-setup.ts's Redis
        // port-forward): a bare `kubectl port-forward` can exit shortly after
        // opening its local listener if the backend pod wasn't fully ready
        // yet at connect time.
        mockLlmPortForward = spawn(
          'bash',
          [
            '-c',
            `while true; do kubectl port-forward -n ${NAMESPACE} svc/kubeclaw-mock-llm ${MOCK_LLM_CTRL_PORT}:11434; sleep 1; done`,
          ],
          { stdio: 'ignore', detached: false },
        );
        await waitForPortOpen(MOCK_LLM_CTRL_PORT, 30_000);

        const pwd = kubectl([
          'get',
          'secret',
          'kubeclaw-redis',
          '-o',
          'jsonpath={.data.admin-password}',
        ]);
        if (!pwd.ok || !pwd.stdout) {
          throw new Error(`failed to read redis admin-password: ${pwd.stderr}`);
        }
        const password = Buffer.from(pwd.stdout, 'base64').toString('utf8');
        const { default: Redis } = await import('ioredis');
        redis = new Redis(
          `redis://orchestrator:${password}@127.0.0.1:${REDIS_LOCAL_PORT}`,
          { maxRetriesPerRequest: 20, connectTimeout: 15_000 },
        );
        await redis.ping();
      },
      10 * 60 * 1000,
    );

    afterAll(async () => {
      if (redis) {
        await redis.quit().catch(() => {});
      }
      if (mockLlmPortForward) {
        try {
          mockLlmPortForward.kill('SIGTERM');
        } catch {
          /* ignore */
        }
      }
      // Belt-and-suspenders (mirrors e2e/global-setup.ts): the retry-loop
      // wrapper is `bash -c 'while true; do kubectl port-forward ...; done'`,
      // so killing the bash process does not reliably kill its inner
      // kubectl grandchild — pkill by port pattern catches it directly.
      spawnSync('pkill', ['-f', `port-forward.*${MOCK_LLM_CTRL_PORT}`], {
        stdio: 'pipe',
      });
      if (clusterHandle) await clusterHandle.teardown();
    });

    /** Install a hook capability and wait for its pod to become Ready. */
    async function installHook(spec: {
      name: string;
      image: string;
      hookPoints: string[];
      order?: number;
      failurePolicy?: 'fail' | 'ignore';
      timeoutMs?: number;
      tools?: string[];
    }): Promise<boolean> {
      await redis!.xadd(
        'kubeclaw:task-requests',
        '*',
        'type',
        'install_capability',
        'groupFolder',
        'http',
        'isMain',
        'true',
        'spec',
        JSON.stringify({ kind: 'hook', ...spec }),
      );

      const ready = await waitUntil(
        () => {
          const r = kubectl(
            [
              'get',
              'pods',
              '-l',
              `app=kubeclaw-cap-${spec.name}`,
              '-o',
              'jsonpath={.items[*].status.conditions[?(@.type=="Ready")].status}',
            ],
            { allowFailure: true },
          );
          const statuses = r.stdout.trim();
          return (
            statuses !== '' && statuses.split(/\s+/).every((s) => s === 'True')
          );
        },
        90_000,
        3000,
      );
      if (!ready) {
        console.warn(
          `[hook e2e] capability '${spec.name}' pod never became Ready`,
        );
      }
      // Give the orchestrator's post-install capabilities_update broadcast a
      // moment to reach the channel pod (same pattern as
      // minikube-live-capabilities.test.ts).
      await new Promise((r) => setTimeout(r, 4000));
      return ready;
    }

    /** Remove a hook capability. Best-effort — failures don't fail the test. */
    async function removeHook(name: string): Promise<void> {
      try {
        await redis!.xadd(
          'kubeclaw:task-requests',
          '*',
          'type',
          'remove_capability',
          'groupFolder',
          'http',
          'isMain',
          'true',
          'name',
          name,
        );
      } catch {
        /* best-effort */
      }
    }

    it('denies a live search_web tool call end to end and creates no tool job', async () => {
      expect(clusterHandle, 'cluster must be set up').not.toBeNull();
      const ready = await installHook({
        name: 'tool-guard',
        image: HOOK_IMAGES.deny,
        hookPoints: ['tool.pre'],
        failurePolicy: 'fail',
      });
      expect(ready, 'hook capability pod must be Ready').toBe(true);

      try {
        const logCheckpoint = new Date().toISOString();

        await fetch(`${MOCK_LLM_CTRL_BASE}/control/clear`, {
          method: 'POST',
        });
        await queueToolCall('search_web', {
          query: 'kubeclaw hook capability',
        });

        expect(await postMessage('search the web please')).toBe(200);

        const denyLogged = await waitUntil(
          () => {
            const logs = channelLogsSince(logCheckpoint);
            return (
              logs.includes('tool call denied by hook') &&
              logs.includes('denied by e2e hook')
            );
          },
          30_000,
          2000,
        );
        expect(
          denyLogged,
          'channel pod logs should show a tool.pre deny with reason "denied by e2e hook"',
        ).toBe(true);

        // No tool job: a tool.pre deny short-circuits before
        // executeToolViaK8s() ever requests a sidecar tool pod for search_web.
        const noToolPod = await waitUntil(
          () =>
            kubectl(
              [
                'get',
                'pods',
                '-l',
                'app=kubeclaw-sidecar-tool',
                '--no-headers',
              ],
              { allowFailure: true },
            ).stdout.trim() === '',
          10_000,
          2000,
        );
        expect(
          noToolPod,
          'no kubeclaw-sidecar-tool pod should have been created for the denied search_web call',
        ).toBe(true);
      } finally {
        await removeHook('tool-guard');
      }
    }, 120_000);

    it('chains a tool.pre mutation to the next hook — the second hook sees the mutated arguments, not the original', async () => {
      // hook-mutate (order 0) rewrites search_web's `query` argument to a
      // marker string. hook-inspect (order 1, dispatched after — "Ordering"
      // in docs/HOOKS.md) denies ONLY if it sees that marker. A deny
      // therefore proves the mutation was still present when the second
      // hook ran — the exact "each hook sees the previous hook's output"
      // behaviour dispatchPreToolHooks implements (src/hooks/dispatcher.ts).
      const readyMutate = await installHook({
        name: 'guard-mutate',
        image: HOOK_IMAGES.mutate,
        hookPoints: ['tool.pre'],
        order: 0,
      });
      const readyInspect = await installHook({
        name: 'guard-inspect',
        image: HOOK_IMAGES.inspect,
        hookPoints: ['tool.pre'],
        order: 1,
      });
      expect(readyMutate && readyInspect, 'both hook pods must be Ready').toBe(
        true,
      );

      try {
        const logCheckpoint = new Date().toISOString();
        await fetch(`${MOCK_LLM_CTRL_BASE}/control/clear`, {
          method: 'POST',
        });
        await queueToolCall('search_web', { query: 'original query' });

        expect(await postMessage('search the web please')).toBe(200);

        const propagated = await waitUntil(
          () => {
            const logs = channelLogsSince(logCheckpoint);
            return (
              logs.includes('tool call denied by hook') &&
              logs.includes('guard-inspect') &&
              logs.includes('hook-inspect saw the mutation marker at tool.pre')
            );
          },
          30_000,
          2000,
        );
        expect(
          propagated,
          "guard-inspect's deny reason should show it observed guard-mutate's rewritten argument",
        ).toBe(true);
      } finally {
        await removeHook('guard-mutate');
        await removeHook('guard-inspect');
      }
    }, 120_000);

    it('chains a tool.post mutation to the next hook — mirrors the tool.pre case at the other phase', async () => {
      // No tool.pre hooks are registered here, so search_web proceeds to
      // executeToolViaK8s(), which fails immediately with "Tool error:
      // Unknown tool: search_web" (search_web has no catalog entry in this
      // harness — see startToolPodSpawnWatcher in src/k8s/ipc-redis.ts).
      // dispatchPostToolHooks then runs on that result regardless of
      // success/failure (src/runtime/direct-llm-runner.ts calls it
      // unconditionally). hook-mutate (order 0) rewrites the result to a
      // marker; hook-inspect (order 1) reacts only if it sees that marker —
      // by deliberately returning `deny` at tool.post, which
      // parseHookResponse (src/hooks/types.ts) rejects as malformed, so the
      // dispatcher treats guard-inspect-post itself as a FAILING hook and
      // resolves it via failurePolicy 'fail': the result is withheld.
      const readyMutate = await installHook({
        name: 'guard-mutate-post',
        image: HOOK_IMAGES.mutate,
        hookPoints: ['tool.post'],
        order: 0,
      });
      const readyInspect = await installHook({
        name: 'guard-inspect-post',
        image: HOOK_IMAGES.inspect,
        hookPoints: ['tool.post'],
        order: 1,
      });
      expect(readyMutate && readyInspect, 'both hook pods must be Ready').toBe(
        true,
      );

      try {
        const logCheckpoint = new Date().toISOString();
        await fetch(`${MOCK_LLM_CTRL_BASE}/control/clear`, {
          method: 'POST',
        });
        await queueToolCall('search_web', { query: 'anything' });

        expect(await postMessage('search the web please')).toBe(200);

        const propagated = await waitUntil(
          () => {
            const logs = channelLogsSince(logCheckpoint);
            return (
              logs.includes('tool result suppressed by failing hook') &&
              logs.includes('guard-inspect-post') &&
              logs.includes("decision 'deny' is not valid at tool.post")
            );
          },
          30_000,
          2000,
        );
        // A 3-substring AND cannot say WHICH part is missing, which is the
        // difference between "the hook was never called" (propagation race),
        // "it was called but never saw the marker" (chaining broke) and "it
        // behaved correctly but the channel log line differs". Report all
        // three, plus each hook container's OWN log, so one run settles it.
        if (!propagated) {
          const logs = channelLogsSince(logCheckpoint);
          throw new Error(
            "guard-inspect-post's failure reason should show it observed " +
              "guard-mutate-post's rewritten result. Which parts were present:\n" +
              `  'tool result suppressed by failing hook': ${logs.includes('tool result suppressed by failing hook')}\n` +
              `  'guard-inspect-post':                     ${logs.includes('guard-inspect-post')}\n` +
              `  "decision 'deny' is not valid at tool.post": ${logs.includes("decision 'deny' is not valid at tool.post")}\n` +
              `--- hook-mutate own log ---\n${hookLogs('guard-mutate-post')}\n` +
              `--- hook-inspect own log ---\n${hookLogs('guard-inspect-post')}\n` +
              `--- channel log since checkpoint ---\n${logs}`,
          );
        }
      } finally {
        await removeHook('guard-mutate-post');
        await removeHook('guard-inspect-post');
      }
    }, 120_000);

    it('fails closed at tool.pre when an individual hook times out — denies the call', async () => {
      // Distinct from hook-ENUMERATION failure (fails open — see
      // src/hooks/dispatcher.ts's applicable()): this is a single
      // *registered* hook that never responds. Its own failurePolicy
      // ('fail', the default) governs, and at tool.pre that means deny.
      const ready = await installHook({
        name: 'guard-hang-pre',
        image: HOOK_IMAGES.hang,
        hookPoints: ['tool.pre'],
        failurePolicy: 'fail',
        timeoutMs: 1000,
      });
      expect(ready, 'hook pod must be Ready').toBe(true);

      try {
        const logCheckpoint = new Date().toISOString();
        await fetch(`${MOCK_LLM_CTRL_BASE}/control/clear`, {
          method: 'POST',
        });
        await queueToolCall('search_web', { query: 'anything' });

        expect(await postMessage('search the web please')).toBe(200);

        const deniedClosed = await waitUntil(
          () => {
            const logs = channelLogsSince(logCheckpoint);
            return (
              logs.includes('tool call denied by hook') &&
              logs.includes("hook 'guard-hang-pre' failed") &&
              logs.includes("failurePolicy is 'fail'")
            );
          },
          30_000,
          2000,
        );
        expect(
          deniedClosed,
          'an unresponsive tool.pre hook should deny the call (fail closed), not allow it through',
        ).toBe(true);
      } finally {
        await removeHook('guard-hang-pre');
      }
    }, 120_000);

    it('fails closed at tool.post when an individual hook times out — withholds the result instead of denying', async () => {
      // deny is not a valid tool.post decision (docs/HOOKS.md), so
      // fail-closed manifests differently here: the result the LLM sees is
      // replaced with an error string rather than the call being denied
      // (the call already ran with real side effects by this point).
      const ready = await installHook({
        name: 'guard-hang-post',
        image: HOOK_IMAGES.hang,
        hookPoints: ['tool.post'],
        failurePolicy: 'fail',
        timeoutMs: 1000,
      });
      expect(ready, 'hook pod must be Ready').toBe(true);

      try {
        const logCheckpoint = new Date().toISOString();
        await fetch(`${MOCK_LLM_CTRL_BASE}/control/clear`, {
          method: 'POST',
        });
        await queueToolCall('search_web', { query: 'anything' });

        expect(await postMessage('search the web please')).toBe(200);

        const withheld = await waitUntil(
          () => {
            const logs = channelLogsSince(logCheckpoint);
            return (
              logs.includes('tool result suppressed by failing hook') &&
              logs.includes("hook 'guard-hang-post' failed") &&
              logs.includes("failurePolicy is 'fail'")
            );
          },
          30_000,
          2000,
        );
        if (!withheld) {
          const logs = channelLogsSince(logCheckpoint);
          throw new Error(
            'an unresponsive tool.post hook should withhold the result (fail ' +
              'closed), not let the raw result through. Which parts were present:\n' +
              `  'tool result suppressed by failing hook': ${logs.includes('tool result suppressed by failing hook')}\n` +
              `  "hook 'guard-hang-post' failed":          ${logs.includes("hook 'guard-hang-post' failed")}\n` +
              `  "failurePolicy is 'fail'":                ${logs.includes("failurePolicy is 'fail'")}\n` +
              `--- hook-hang own log ---\n${hookLogs('guard-hang-post')}\n` +
              `--- channel log since checkpoint ---\n${logs}`,
          );
        }
      } finally {
        await removeHook('guard-hang-post');
      }
    }, 120_000);

    it('applies the default scope rule live — hooks an external tool, never calls the hook for an in-process tool', async () => {
      // No `tools` field: default scope. search_web executes outside the
      // channel pod (no local handler in direct-llm-runner.ts's tool
      // switch) so it IS hookable by default; schedule_task is handled
      // in-process (STATIC_TOOL_NAMES) so it is excluded by default and
      // the dispatcher must never even POST to the hook for it — proven
      // here from the hook pod's OWN request log, not just the absence of
      // a deny (isHookableTool's unit tests already cover the rule itself;
      // this proves the wiring reaches a real HTTP dispatch decision).
      const ready = await installHook({
        name: 'guard-scope',
        image: HOOK_IMAGES.deny,
        hookPoints: ['tool.pre'],
      });
      expect(ready, 'hook pod must be Ready').toBe(true);

      try {
        await fetch(`${MOCK_LLM_CTRL_BASE}/control/clear`, {
          method: 'POST',
        });
        await queueToolCall('search_web', { query: 'anything' });
        await queueToolCall('schedule_task', {
          description: 'e2e default-scope probe',
          when: '2099-01-01T00:00:00Z',
        });

        expect(await postMessage('do two things please')).toBe(200);

        // Wait for both tool rounds to complete: the hook pod logs one
        // line per POST /hook it receives (src/index.js in hook-deny).
        const sawSearchWeb = await waitUntil(
          () => hookLogs('guard-scope').includes('tool=search_web'),
          30_000,
          2000,
        );
        expect(sawSearchWeb, 'search_web must have reached the hook').toBe(
          true,
        );

        // Give schedule_task's round a moment to run through in-process —
        // it never touches the hook pod at all, so there's no log line to
        // wait FOR; wait a fixed grace period instead, then assert absence.
        await new Promise((r) => setTimeout(r, 5000));
        const logs = hookLogs('guard-scope');
        expect(
          logs.includes('tool=schedule_task'),
          'schedule_task is an in-process tool and must never reach the hook under the default scope rule',
        ).toBe(false);
      } finally {
        await removeHook('guard-scope');
      }
    }, 120_000);
  },
);

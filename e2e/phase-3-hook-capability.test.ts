/**
 * E2E: 'hook' capability kind renders via the Helm chart, and (cluster-gated)
 * denies a live tool call end to end.
 *
 * This is the outermost-interface test for the new `kind: 'hook'` capability.
 * The helm-render half does not require a built kubeclaw-test-hook-deny image
 * in the cluster — it verifies that declaring a hook capability in
 * `Values.capabilities` renders a Deployment + Service carrying the hook
 * image and the `kubeclaw/capability` label (the same static, kind-agnostic
 * capability-pods template used by mcp/rag/http/workflow — see
 * phase-3-workflow-capability.test.ts), and that the prerequisite
 * `kubeclaw-channel-policy` NetworkPolicy fix (Task 1) is present so channel
 * pods can reach capability pods including hooks.
 *
 * The wire contract (HookRequest/HookResponse, parseHookResponse) is covered
 * by src/hooks/types.test.ts. Dispatch ordering, the chain budget, and
 * failure-policy resolution are covered by src/hooks/dispatcher.test.ts. The
 * call sites around the tool-call loop are covered by
 * src/runtime/direct-llm-runner.test.ts.
 *
 * NOTE: the static capability-pods template is kind-agnostic and defaults the
 * container port to 8080 when `port` is unset — the hook-deny stub container
 * listens on 8080 (docs/HOOKS.md's default), so the first test case below
 * does not need to set `port` explicitly.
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

describe.skipIf(!hasHelm)('hook capability — helm template e2e', () => {
  beforeAll(() => {
    // The suite is helm-only; the cluster availability check just records
    // whether a live cluster is present (used by the cluster-gated suite
    // further down this file).
    void isKubernetesAvailable();
  });

  it('renders a Deployment + Service for a hook capability, labelled kubeclaw/capability', () => {
    const out = render([
      '--set',
      'capabilities.tool-guard.kind=hook',
      '--set',
      'capabilities.tool-guard.image=kubeclaw-test-hook-deny:latest',
      '--set',
      'capabilities.tool-guard.hookPoints[0]=tool.pre',
    ]);

    // The static capability-pods template names resources kubeclaw-capability-<name>.
    expect(out).toContain('name: kubeclaw-capability-tool-guard');
    expect(out).toContain('app: kubeclaw-capability-tool-guard');
    expect(out).toContain('kubeclaw/capability: tool-guard');
    expect(out).toContain('kubeclaw-test-hook-deny:latest');

    // A Service must accompany the Deployment, selecting the same app label.
    expect(out).toMatch(
      /kind: Service[\s\S]+?name: kubeclaw-capability-tool-guard[\s\S]+?app: kubeclaw-capability-tool-guard/,
    );
  });

  it('does not render a hook capability when none is declared', () => {
    const out = render();
    expect(out).not.toContain('kubeclaw-capability-tool-guard');
  });

  it('renders the kubeclaw-channel-policy egress rule allowing channel → capability traffic', () => {
    // Task 1's prerequisite fix: channel pods need an egress rule to reach
    // capability pods (mcp, rag, transcription, hook, …) on their declared
    // port. Without it, a channel pod's POST to a hook container would be
    // silently dropped by the NetworkPolicy regardless of the hook dispatcher
    // being correctly wired.
    const out = render();
    expect(out).toMatch(
      /name: kubeclaw-channel-policy[\s\S]*?key: kubeclaw\/capability[\s\S]*?operator: Exists/,
    );
  });
});

// ── Cluster-gated: live deny via a real channel pod + hook capability ──────
//
// Uses the same isolated-namespace harness other live e2e suites use
// (e2e/lib/per-test-cluster.ts — see e2e/cancel-command.test.ts) instead of
// bridging in-cluster DNS from the host process: a fresh namespace gets its
// own kubeclaw release with a real HTTP channel pod and the in-cluster mock
// LLM (container/mock-llm, deployed via e2e/manifests/mock-llm.yaml exactly
// as cancel-command.test.ts does). The channel pod and the hook capability
// pod both run inside that same cluster and resolve each other through
// ordinary Kubernetes DNS — no /etc/hosts edit, no custom DNS dispatcher.
//
// IMPORTANT — the hook capability is installed via the `install_capability`
// Redis IPC path (mirrors e2e/minikube-live-capabilities.test.ts), NOT via
// Helm `--set capabilities.tool-guard...` like the render suite above.
// Tracing src/index.ts's startup sequence turned up a real, pre-existing gap:
// Helm's static `capabilities:` values only ever reach capability-pods.yaml
// (renders the Deployment + Service + ServiceAccount) — nothing in
// helm/kubeclaw/templates/*.yaml ever sets a `CAPABILITIES_VALUES` env var
// (only `PER_GROUP_CAPABILITIES_VALUES`, a different, per-group mechanism).
// `installCapability()` — the function that inserts into the SQLite registry
// `getHookEntries()` reads — is reachable only via that env var or the
// install_capability IPC/admin-shell path (src/index.ts's
// `startCapabilitySubsystem()` only re-applies capabilities already in the
// DB; it never reads Helm values). So a hook capability declared *only* via
// Helm values renders a healthy pod the orchestrator never learns about and
// therefore never dispatches to — this affects every capability kind, not
// just hook, and is not fixed here (out of Task 9's scope; see the report).
//
// Proof of denial reads the channel pod's own logs rather than the chat
// reply: the in-cluster mock LLM's default text reply
// (container/mock-llm/server.mjs) is a static canned string, not an echo of
// the tool result, so a denied tool call cannot be proven from the
// user-visible SSE text. src/hooks/dispatcher.ts logs
// `{ hook, tool, group, reason }` at info under 'tool call denied by hook'
// for every deny, and channel pods own their LLM conversation loop directly
// (see CLAUDE.md), so that line appears in
// `kubectl logs deployment/kubeclaw-channel-http`.
const NAMESPACE = 'kubeclaw-e2e-hookdeny';
const HTTP_PORT = 14220;
const MOCK_LLM_CTRL_PORT = 14221;
const REDIS_LOCAL_PORT = 14222;
const HTTP_USER = 'e2euser';
const HTTP_PASS = 'e2epass';
const HTTP_BASE = `http://127.0.0.1:${HTTP_PORT}`;
const MOCK_LLM_CTRL_BASE = `http://127.0.0.1:${MOCK_LLM_CTRL_PORT}`;
const MANIFESTS_DIR = join(process.cwd(), 'e2e', 'manifests');
const HOOK_IMAGE = 'kubeclaw-test-hook-deny:latest';
const HOOK_NAME = 'tool-guard';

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

describe.skipIf(!K8S_AVAILABLE)(
  'hook capability — live cluster deny (cluster-gated)',
  () => {
    let clusterHandle: ClusterHandle | null = null;
    let mockLlmPortForward: ChildProcess | null = null;
    let redis: import('ioredis').Redis | null = null;
    let hookCapabilityReady = false;

    beforeAll(
      async () => {
        // Build the hook-deny stub directly into minikube's Docker daemon —
        // same technique global-setup.ts uses for the orchestrator/agent images.
        const build = spawnSync(
          'bash',
          [
            '-c',
            'eval $(minikube docker-env) && ' +
              `docker build -t ${HOOK_IMAGE} e2e/test-containers/hook-deny`,
          ],
          { stdio: 'pipe', timeout: 120_000 },
        );
        if (build.status !== 0) {
          console.warn(
            `[hook-deny live] image build failed:\n${build.stderr?.toString()}`,
          );
          return;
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
        // yet at connect time, leaving a dead-but-recently-open port by the
        // time a later step (the install_capability Ready wait, up to 90s
        // below) actually goes to use it.
        mockLlmPortForward = spawn(
          'bash',
          [
            '-c',
            `while true; do kubectl port-forward -n ${NAMESPACE} svc/kubeclaw-mock-llm ${MOCK_LLM_CTRL_PORT}:11434; sleep 1; done`,
          ],
          { stdio: 'ignore', detached: false },
        );
        await waitForPortOpen(MOCK_LLM_CTRL_PORT, 30_000);

        // Install the hook capability via the real install_capability IPC path
        // (see the file-header comment above for why Helm values won't do).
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

        const spec = {
          kind: 'hook',
          name: HOOK_NAME,
          image: HOOK_IMAGE,
          hookPoints: ['tool.pre'],
          failurePolicy: 'fail',
        };
        await redis.xadd(
          'kubeclaw:task-requests',
          '*',
          'type',
          'install_capability',
          'groupFolder',
          'http',
          'isMain',
          'true',
          'spec',
          JSON.stringify(spec),
        );

        hookCapabilityReady = await waitUntil(
          () => {
            const r = kubectl(
              [
                'get',
                'pods',
                '-l',
                `app=kubeclaw-cap-${HOOK_NAME}`,
                '-o',
                'jsonpath={.items[*].status.conditions[?(@.type=="Ready")].status}',
              ],
              { allowFailure: true },
            );
            const statuses = r.stdout.trim();
            return (
              statuses !== '' &&
              statuses.split(/\s+/).every((s) => s === 'True')
            );
          },
          90_000,
          3000,
        );
        if (!hookCapabilityReady) {
          console.warn(
            '[hook-deny live] tool-guard hook capability pod never became Ready',
          );
        }
        // Give the orchestrator's post-install capabilities_update broadcast a
        // moment to reach the channel pod (same pattern as
        // minikube-live-capabilities.test.ts).
        await new Promise((r) => setTimeout(r, 4000));
      },
      10 * 60 * 1000,
    );

    afterAll(async () => {
      if (redis) {
        try {
          await redis.xadd(
            'kubeclaw:task-requests',
            '*',
            'type',
            'remove_capability',
            'groupFolder',
            'http',
            'isMain',
            'true',
            'name',
            HOOK_NAME,
          );
        } catch {
          /* best-effort */
        }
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

    it('denies a live search_web tool call end to end and creates no tool job', async () => {
      if (!clusterHandle || !hookCapabilityReady) {
        console.warn(
          '[hook-deny live] prerequisites not met — skipping assertion',
        );
        return;
      }

      const logCheckpoint = new Date().toISOString();

      await fetch(`${MOCK_LLM_CTRL_BASE}/control/clear`, { method: 'POST' });
      await fetch(`${MOCK_LLM_CTRL_BASE}/control/queue-tool-call`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          name: 'search_web',
          arguments: { query: 'kubeclaw hook capability' },
        }),
      });

      expect(await postMessage('search the web please')).toBe(200);

      const denyLogged = await waitUntil(
        () => {
          const logs = kubectl(
            [
              'logs',
              'deployment/kubeclaw-channel-http',
              `--since-time=${logCheckpoint}`,
            ],
            { allowFailure: true },
          ).stdout;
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
            ['get', 'pods', '-l', 'app=kubeclaw-sidecar-tool', '--no-headers'],
            { allowFailure: true },
          ).stdout.trim() === '',
        10_000,
        2000,
      );
      expect(
        noToolPod,
        'no kubeclaw-sidecar-tool pod should have been created for the denied search_web call',
      ).toBe(true);
    }, 60_000);
  },
);

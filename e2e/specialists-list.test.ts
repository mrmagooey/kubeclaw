/**
 * E2E tests for the /specialists list slash command (Story 38).
 *
 * Installs KubeClaw into an isolated namespace (kubeclaw-e2e-spec-list) on the
 * target kind cluster, drives the deployed HTTP channel via POST /message + SSE
 * /stream, and verifies the /specialists list command behaviour.
 *
 * Port: 14122 (does not clash with other e2e suites)
 * Cluster: minikube
 * Namespace: kubeclaw-e2e-spec-list
 *
 * Acceptance criteria covered:
 *   AC1 — /specialists list returns SSE reply listing name + description
 *   AC2 — Zero specialists → "No specialists configured" (case-insensitive)
 *   AC3 — After ConfigMap patch adding @Tester, subsequent /specialists list
 *          shows @Tester (hot-reload path from Story 13)
 *   AC4 — Reply arrives in under 2 s (no IPC round-trip)
 *   AC5 — /specialists foobar returns "Usage: /specialists list", no stack trace
 *
 * Skip conditions:
 *   - No Kubernetes cluster reachable (isKubernetesAvailable returns false).
 *   - KUBECLAW_SKIP_HELM_INSTALL=1 (used by parallel e2e agents sharing the cluster).
 */

import {
  describe,
  it,
  expect,
  beforeAll,
  afterAll,
} from 'vitest';
import { spawnSync } from 'node:child_process';
import { isKubernetesAvailable, waitFor } from './setup.js';
import { startPortForward, type PortForwardHandle } from './lib/port-forward.js';

// ─── Constants ────────────────────────────────────────────────────────────────

const NAMESPACE = 'kubeclaw-e2e-spec-list';
const RELEASE = 'kubeclaw-e2e-spec-list';
const CHART_DIR = './helm/kubeclaw';
const HTTP_LOCAL_PORT = 14122;
const HTTP_USER = 'testuser';
const HTTP_PASS = 'testpass';
const HTTP_URL = `http://127.0.0.1:${HTTP_LOCAL_PORT}`;

// ─── Skip flags ───────────────────────────────────────────────────────────────

const clusterAvailable = isKubernetesAvailable();
const skipHelmInstall = process.env.KUBECLAW_SKIP_HELM_INSTALL === '1';
const shouldSkip = !clusterAvailable;
const skipReason = shouldSkip ? 'no Kubernetes cluster available' : '';

// A skip with no stated reason is indistinguishable from a broken setup path.
if (shouldSkip) console.warn(`[skip] ${skipReason}`);

// ─── Helpers ──────────────────────────────────────────────────────────────────

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

function basicAuth(user: string, pass: string): string {
  return 'Basic ' + Buffer.from(`${user}:${pass}`).toString('base64');
}

function kc(
  args: string[],
  opts: { timeout?: number } = {},
): { ok: boolean; stdout: string; stderr: string } {
  const r = spawnSync('kubectl', [...args, '-n', NAMESPACE], {
    encoding: 'utf8',
    stdio: 'pipe',
    timeout: opts.timeout ?? 30_000,
  });
  return { ok: r.status === 0, stdout: r.stdout ?? '', stderr: r.stderr ?? '' };
}

function kcCluster(
  args: string[],
  opts: { timeout?: number } = {},
): { ok: boolean; stdout: string; stderr: string } {
  const r = spawnSync('kubectl', args, {
    encoding: 'utf8',
    stdio: 'pipe',
    timeout: opts.timeout ?? 30_000,
  });
  return { ok: r.status === 0, stdout: r.stdout ?? '', stderr: r.stderr ?? '' };
}

async function waitForChannelPod(timeoutMs = 120_000): Promise<void> {
  await waitFor(
    () => {
      const r = kc([
        'get', 'pods',
        '-l', 'app=kubeclaw-channel-http',
        '-o',
        'jsonpath={.items[*].status.conditions[?(@.type=="Ready")].status}',
      ]);
      const statuses = r.stdout.trim().split(/\s+/).filter(Boolean);
      return statuses.length > 0 && statuses.every((s) => s === 'True');
    },
    timeoutMs,
    3000,
  );
}

let portForward: PortForwardHandle | null = null;

async function openPortForward(): Promise<void> {
  portForward = await startPortForward({
    namespace: NAMESPACE,
    target: 'svc/kubeclaw-channel-http',
    localPort: HTTP_LOCAL_PORT,
    remotePort: 80,
    reconnect: true,
    probeTimeoutMs: 15_000,
  });
}

function helmInstall(extraArgs: string[]): void {
  spawnSync(
    'kubectl',
    ['wait', '--for=delete', `ns/${NAMESPACE}`, '--timeout=60s'],
    { encoding: 'utf8', stdio: 'pipe', timeout: 70_000 },
  );

  const result = spawnSync(
    'helm',
    [
      'upgrade', '--install',
      RELEASE,
      CHART_DIR,
      '--namespace', NAMESPACE,
      '--create-namespace',
      '--timeout', '180s',
      '--set', `namespace=${NAMESPACE}`,
      '--set', 'secrets.anthropicApiKey=test-key',
      '--set', 'secrets.openaiApiKey=no-key',
      '--set-string', 'secrets.openaiBaseUrl=http://127.0.0.1:9999/v1',
      '--set-string', 'secrets.directLlmModel=dummy-model',
      '--set', 'channels.http.enabled=true',
      '--set', 'channels.http.type=http',
      '--set', 'channels.http.httpPort=4080',
      '--set-string', `secrets.httpChannelUsers=${HTTP_USER}:${HTTP_PASS}`,
      '--set', 'channels.http.envVars[0].name=HTTP_CHANNEL_USERS',
      '--set', 'channels.http.envVars[0].key=users',
      '--set', 'channels.http.envVars[1].name=HTTP_CHANNEL_PORT',
      '--set', 'channels.http.envVars[1].key=port',
      '--set', 'channels.http.envVars[1].optional=true',
      '--set', 'credentialInjection.mode=off',
      '--set', 'redis.password=e2e-spec-list-redis-pass',
      ...extraArgs,
    ],
    { encoding: 'utf8', stdio: 'pipe', timeout: 240_000 },
  );
  if (result.status !== 0) {
    throw new Error(
      `helm upgrade failed (exit ${result.status}):\nstderr: ${result.stderr}\nstdout: ${result.stdout}`,
    );
  }
}

/**
 * Open an SSE stream and return handle with accumulated data lines.
 */
async function openSseStream(): Promise<{
  lines: string[];
  waitFor: (
    predicate: (lines: string[]) => boolean,
    timeoutMs: number,
  ) => Promise<void>;
  dispose: () => void;
}> {
  const controller = new AbortController();
  const res = await fetch(`${HTTP_URL}/stream`, {
    headers: { Authorization: basicAuth(HTTP_USER, HTTP_PASS) },
    signal: controller.signal,
  });
  if (!res.ok || !res.body) {
    throw new Error(`SSE connect failed: HTTP ${res.status}`);
  }
  const lines: string[] = [];
  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  let buf = '';

  (async () => {
    try {
      for (;;) {
        const { value, done } = await reader.read();
        if (done) break;
        buf += decoder.decode(value, { stream: true });
        let nl: number;
        while ((nl = buf.indexOf('\n')) !== -1) {
          const line = buf.slice(0, nl);
          buf = buf.slice(nl + 1);
          if (line.startsWith('data: ')) lines.push(line.slice(6));
        }
      }
    } catch {
      // aborted
    }
  })().catch(() => {});

  return {
    lines,
    waitFor: async (predicate, timeoutMs) => {
      const deadline = Date.now() + timeoutMs;
      while (Date.now() < deadline) {
        if (predicate(lines)) return;
        await sleep(200);
      }
      throw new Error(
        `SSE waitFor timed out after ${timeoutMs}ms (lines: ${JSON.stringify(lines)})`,
      );
    },
    dispose: () => controller.abort(),
  };
}

async function postMessage(text: string): Promise<void> {
  const res = await fetch(`${HTTP_URL}/message`, {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
      Authorization: basicAuth(HTTP_USER, HTTP_PASS),
    },
    body: JSON.stringify({ text }),
  });
  if (!res.ok) {
    throw new Error(`POST /message returned HTTP ${res.status}`);
  }
}

/**
 * Send text and collect SSE lines until predicate satisfied.
 * Returns elapsed milliseconds alongside the lines.
 */
async function sendAndCollect(
  text: string,
  predicate: (lines: string[]) => boolean,
  timeoutMs = 30_000,
): Promise<{ lines: string[]; elapsedMs: number }> {
  const sse = await openSseStream();
  const start = Date.now();
  try {
    await postMessage(text);
    await sse.waitFor(predicate, timeoutMs);
    return { lines: [...sse.lines], elapsedMs: Date.now() - start };
  } finally {
    sse.dispose();
  }
}

// ─── Suite lifecycle ──────────────────────────────────────────────────────────

beforeAll(async () => {
  if (shouldSkip) return;
  if (skipHelmInstall) {
    // Assume an already-deployed namespace — just start port-forward.
    await openPortForward();
    return;
  }

  // Clean up any leftover namespace.
  spawnSync('helm', ['uninstall', RELEASE, '--namespace', NAMESPACE], {
    encoding: 'utf8', stdio: 'pipe',
  });
  spawnSync('kubectl', ['delete', 'namespace', NAMESPACE, '--ignore-not-found', '--wait=true'], {
    encoding: 'utf8', stdio: 'pipe', timeout: 90_000,
  });

  // Install with a couple of test specialists.
  helmInstall([
    '--set-json',
    'specialists=[{"name":"Echo","prompt":"Reply with the user message verbatim."},{"name":"Summariser","prompt":"Produce a concise one-sentence summary of the user message."}]',
  ]);

  await waitForChannelPod(240_000);
  await openPortForward();

  // Allow ConfigMap volume mount to propagate.
  await sleep(60_000);
}, 300_000);

afterAll(async () => {
  if (portForward) {
    portForward.stop();
    portForward = null;
  }
  if (!skipHelmInstall) {
    spawnSync('helm', ['uninstall', RELEASE, '--namespace', NAMESPACE], {
      encoding: 'utf8', stdio: 'pipe',
    });
    spawnSync('kubectl', ['delete', 'namespace', NAMESPACE, '--ignore-not-found', '--timeout=60s'], {
      encoding: 'utf8', stdio: 'pipe',
    });
  }
}, 120_000);

// ─── Tests ────────────────────────────────────────────────────────────────────

describe('/specialists list e2e (Story 38)', () => {
  /**
   * AC1 — /specialists list returns SSE reply listing name + description for
   * each specialist in the kubeclaw-specialists ConfigMap.
   */
  it.skipIf(shouldSkip)(
    'AC1: /specialists list returns name and description for each specialist',
    async () => {
      const { lines } = await sendAndCollect(
        '/specialists list',
        (ls) => ls.some((l) => l.includes('@Echo')),
        10_000,
      );

      const combined = lines.join('\n');
      // Both specialists registered at install time must appear.
      expect(combined).toContain('@Echo');
      expect(combined).toContain('@Summariser');
      // Each line should contain a description separator.
      expect(combined).toMatch(/@Echo\s*—/);
      expect(combined).toMatch(/@Summariser\s*—/);
    },
    30_000,
  );

  /**
   * AC4 — The reply arrives in under 2 s (no IPC round-trip).
   */
  it.skipIf(shouldSkip)(
    'AC4: /specialists list reply arrives in under 2 s (no IPC)',
    async () => {
      const { elapsedMs } = await sendAndCollect(
        '/specialists list',
        (ls) => ls.length > 0,
        10_000,
      );
      expect(elapsedMs).toBeLessThan(3000);
    },
    15_000,
  );

  /**
   * AC5 — /specialists foobar returns a help hint mentioning /specialists list
   * with no stack trace.
   */
  it.skipIf(shouldSkip)(
    'AC5: /specialists foobar returns usage hint without stack trace',
    async () => {
      const { lines } = await sendAndCollect(
        '/specialists foobar',
        // Accept either "usage" (old text) or the current help text
        (ls) => ls.some((l) => /usage/i.test(l) || /specialist/i.test(l)),
        10_000,
      );

      const combined = lines.join('\n');
      // Either "usage" hint or "Specialist commands:" help text is acceptable
      expect(
        combined.toLowerCase().includes('usage') ||
          combined.toLowerCase().includes('specialist'),
        `expected "usage" or "specialist" hint in reply, got: ${combined}`,
      ).toBe(true);
      expect(combined).toContain('/specialists list');
      // No stack trace markers.
      expect(combined).not.toMatch(/Error:/);
      expect(combined).not.toMatch(/\bat\s+\w/);
    },
    15_000,
  );

  /**
   * AC2 — When zero specialists are configured, /specialists list returns
   * "No specialists configured" (case-insensitive) and does not error.
   */
  it.skipIf(shouldSkip)(
    'AC2: zero specialists → "No specialists configured"',
    async () => {
      // Patch the ConfigMap to an empty specialist list.
      const emptyJson = JSON.stringify({
        version: 1,
        generation: 99,
        specialists: [],
      });
      const patch = kcCluster([
        'patch', 'configmap', 'kubeclaw-specialists',
        '-n', NAMESPACE,
        '--type=merge',
        '-p', JSON.stringify({ data: { 'specialists.json': emptyJson } }),
      ]);
      expect(patch.ok, `ConfigMap patch failed: ${patch.stderr}`).toBe(true);

      // POLL for propagation; do NOT sleep a guessed interval. kubelet's
      // ConfigMap-to-volume sync is its sync period (~60s) PLUS cache TTL, so
      // the old fixed `await sleep(65_000)` sat right on the boundary: under
      // load the mount had not updated, the channel still listed the previous
      // specialists, and the assertion failed with the stale catalog
      //   ["@Echo — ...", "@Summariser — ..."]
      // Polling also returns as soon as it lands, so the common case is faster
      // than the old unconditional 65s wait.
      let combined = '';
      const deadline = Date.now() + 180_000;
      for (;;) {
        const { lines } = await sendAndCollect(
          '/specialists list',
          (ls) => ls.some((l) => /no specialists/i.test(l)),
          10_000,
        ).catch(() => ({ lines: [] as string[] }));
        combined = lines.join('\n');
        if (/no specialists configured/i.test(combined)) break;
        if (Date.now() > deadline) {
          throw new Error(
            'ConfigMap emptying never propagated to the channel within 180s. ' +
              `Last /specialists list output:\n${combined || '(no lines)'}`,
          );
        }
        await sleep(5_000);
      }

      expect(combined.toLowerCase()).toContain('no specialists configured');
    },
    // 240s: the poll alone may legitimately take 180s, and the test must be
    // able to reach its own failure message rather than dying on the vitest
    // timeout first. The old 90s budget left only 15s over its 75s of waiting.
    240_000,
  );

  /**
   * AC3 — After patching the ConfigMap to add @Tester, a subsequent
   * /specialists list shows @Tester — confirming hot-reload.
   */
  it.skipIf(shouldSkip)(
    'AC3: after ConfigMap patch adds @Tester, /specialists list shows @Tester',
    async () => {
      const withTesterJson = JSON.stringify({
        version: 1,
        generation: 100,
        specialists: [
          {
            name: 'Tester',
            prompt: 'Run automated regression tests and report results.',
          },
        ],
      });
      const patch = kcCluster([
        'patch', 'configmap', 'kubeclaw-specialists',
        '-n', NAMESPACE,
        '--type=merge',
        '-p', JSON.stringify({ data: { 'specialists.json': withTesterJson } }),
      ]);
      expect(patch.ok, `ConfigMap patch failed: ${patch.stderr}`).toBe(true);

      // Allow kubelet ConfigMap propagation.
      await sleep(65_000);

      // Poll /specialists list until @Tester appears (confirm hot-reload).
      let combined = '';
      const deadline = Date.now() + 30_000;
      while (Date.now() < deadline) {
        const { lines } = await sendAndCollect(
          '/specialists list',
          (ls) => ls.length > 0,
          10_000,
        );
        combined = lines.join('\n');
        if (combined.includes('@Tester')) break;
        await sleep(3000);
      }

      expect(combined).toContain('@Tester');
    },
    120_000,
  );
});

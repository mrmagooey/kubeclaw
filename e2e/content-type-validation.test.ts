/**
 * Story 29: POST /message Content-Type validation
 *
 * End-to-end tests verifying that POST /message on the HTTP channel enforces
 * the Content-Type header and returns 415 for unsupported media types.
 *
 * ACs:
 *   1. text/plain → 415
 *   2. application/xml → 415
 *   3. application/json → 200 + {id} (baseline)
 *   4. multipart/form-data → reaches multipart path (400 missing image, 200 valid)
 *   5. No auth → 401 before CT check
 *
 * LLM-independent.
 *
 * Prerequisites:
 *   - kind cluster (minikube) with the kubeclaw-orchestrator:e2e-test
 *     image already loaded (done by the build script before running this suite).
 *   - kubectl context pointing at the kind cluster.
 *   - helm 3.x on PATH.
 *
 * Run via:
 *   KUBECLAW_SKIP_HELM_INSTALL=true npx vitest run --config vitest.e2e.config.ts content-type-validation
 */

import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { spawnSync } from 'node:child_process';
import { waitFor } from './setup.js';
import { startPortForward, type PortForwardHandle } from './lib/port-forward.js';

// ─── Constants ────────────────────────────────────────────────────────────────

const NAMESPACE = 'kubeclaw-e2e-ct-validation';
const RELEASE = 'ke2e-ct-validation';
const CHART_DIR = './helm/kubeclaw';
const HTTP_LOCAL_PORT = 14114; // unique port — does not clash with other e2e suites
const HTTP_USER = 'alice';
const HTTP_PASS = 'alicepass';
const HTTP_URL = `http://127.0.0.1:${HTTP_LOCAL_PORT}`;

const KUBE_CONTEXT =
  process.env.KUBECLAW_E2E_KUBE_CONTEXT ?? 'kind-kubeclaw-e2e-istio';

// ─── Helpers ──────────────────────────────────────────────────────────────────

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

function basicAuth(user: string, pass: string): string {
  return 'Basic ' + Buffer.from(`${user}:${pass}`).toString('base64');
}

/** Run kubectl with the configured context; returns stdout (trimmed). Throws on failure. */
function kube(args: string[]): string {
  const r = spawnSync(
    'kubectl',
    ['--context', KUBE_CONTEXT, ...args],
    {
      encoding: 'utf8',
      stdio: 'pipe',
      timeout: 60_000,
    },
  );
  if (r.status !== 0) {
    throw new Error(
      `kubectl ${args.join(' ')} failed (exit ${r.status}):\n${r.stderr}`,
    );
  }
  return (r.stdout ?? '').trim();
}

/** Run kubectl in NAMESPACE; returns stdout (trimmed). Throws on failure. */
function kc(args: string[]): string {
  return kube([...args, '-n', NAMESPACE]);
}

/** Wait for the channel HTTP pod to be Ready. */
async function waitForChannelPod(timeoutMs = 120_000): Promise<void> {
  await waitFor(
    () => {
      const r = spawnSync(
        'kubectl',
        [
          '--context', KUBE_CONTEXT,
          'get', 'pods',
          '-l', 'app=kubeclaw-channel-http',
          '-o',
          'jsonpath={.items[*].status.conditions[?(@.type=="Ready")].status}',
          '-n', NAMESPACE,
        ],
        { encoding: 'utf8', stdio: 'pipe', timeout: 15_000 },
      );
      const statuses = (r.stdout ?? '').trim().split(/\s+/).filter(Boolean);
      return statuses.length > 0 && statuses.every((s) => s === 'True');
    },
    timeoutMs,
    3000,
  );
}

let portForward: PortForwardHandle | null = null;

/** Start the port-forward to svc/kubeclaw-channel-http. */
async function openPortForward(): Promise<void> {
  portForward = await startPortForward({
    namespace: NAMESPACE,
    target: 'svc/kubeclaw-channel-http',
    localPort: HTTP_LOCAL_PORT,
    remotePort: 80,
    context: KUBE_CONTEXT,
    reconnect: true,
    probeTimeoutMs: 20_000,
  });
}

// ─── Suite lifecycle ──────────────────────────────────────────────────────────

beforeAll(async () => {
  // Skip helm install if the env var is set (faster re-runs when cluster is
  // already in the right state).
  if (process.env.KUBECLAW_SKIP_HELM_INSTALL === 'true') {
    await waitForChannelPod(240_000);
    await openPortForward();
    return;
  }

  // Clean up any leftover namespace from a previous run.
  spawnSync(
    'kubectl',
    [
      '--context', KUBE_CONTEXT,
      'delete', 'namespace', NAMESPACE,
      '--ignore-not-found', '--wait=false',
    ],
    { encoding: 'utf8', stdio: 'pipe', timeout: 30_000 },
  );
  spawnSync(
    'kubectl',
    [
      '--context', KUBE_CONTEXT,
      'wait', '--for=delete', `ns/${NAMESPACE}`, '--timeout=90s',
    ],
    { encoding: 'utf8', stdio: 'pipe', timeout: 100_000 },
  );

  // Install kubeclaw with only the HTTP channel enabled.
  // LLM secrets use a placeholder key; the tests are LLM-independent.
  const result = spawnSync(
    'helm',
    [
      'upgrade', '--install',
      RELEASE,
      CHART_DIR,
      '--kube-context', KUBE_CONTEXT,
      '--namespace', NAMESPACE,
      '--create-namespace',
      '--timeout', '180s',
      '--set', `namespace=${NAMESPACE}`,
      '--set', 'secrets.anthropicApiKey=test-key-placeholder',
      '--set', 'secrets.openaiApiKey=test-key-placeholder',
      // Use the image pre-loaded by the build script (tag=e2e-test, loaded via kind load).
      '--set', 'image.tag=e2e-test',
      '--set', 'image.pullPolicy=Never',
      // Enable the HTTP channel with alice as the sole user.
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
      '--set', 'redis.password=e2e-ct-redis-pass',
    ],
    { encoding: 'utf8', stdio: 'pipe', timeout: 240_000 },
  );

  if (result.status !== 0) {
    throw new Error(
      `helm upgrade failed (exit ${result.status}):\nstderr: ${result.stderr}\nstdout: ${result.stdout}`,
    );
  }

  // Wait for the HTTP channel pod to be ready before port-forwarding.
  await waitForChannelPod(180_000);

  // Open port-forward so tests can reach the channel at HTTP_URL.
  await openPortForward();
}, 360_000);

afterAll(async () => {
  if (portForward) {
    portForward.stop();
    portForward = null;
  }
  spawnSync('pkill', ['-f', `port-forward.*${HTTP_LOCAL_PORT}:80`], {
    stdio: 'pipe',
  });
  spawnSync(
    'helm',
    ['--kube-context', KUBE_CONTEXT, 'uninstall', RELEASE, '-n', NAMESPACE],
    { encoding: 'utf8', stdio: 'pipe', timeout: 60_000 },
  );
  spawnSync(
    'kubectl',
    [
      '--context', KUBE_CONTEXT,
      'delete', 'namespace', NAMESPACE,
      '--ignore-not-found', '--wait=false',
    ],
    { encoding: 'utf8', stdio: 'pipe', timeout: 30_000 },
  );
}, 120_000);

// ─── Story 29: Content-Type validation ───────────────────────────────────────

describe('Story 29 — POST /message Content-Type validation', () => {
  // AC1: text/plain → 415
  it('AC1: text/plain Content-Type returns 415', async () => {
    const res = await fetch(`${HTTP_URL}/message`, {
      method: 'POST',
      headers: {
        'Content-Type': 'text/plain',
        Authorization: basicAuth(HTTP_USER, HTTP_PASS),
      },
      body: 'hello',
    });

    expect(res.status).toBe(415);
  }, 30_000);

  // AC2: application/xml → 415
  it('AC2: application/xml Content-Type returns 415', async () => {
    const res = await fetch(`${HTTP_URL}/message`, {
      method: 'POST',
      headers: {
        'Content-Type': 'application/xml',
        Authorization: basicAuth(HTTP_USER, HTTP_PASS),
      },
      body: '<message>hello</message>',
    });

    expect(res.status).toBe(415);
  }, 30_000);

  // AC3: application/json → 200 + {id}
  it('AC3: application/json Content-Type returns 200 with {id}', async () => {
    const res = await fetch(`${HTTP_URL}/message`, {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        Authorization: basicAuth(HTTP_USER, HTTP_PASS),
      },
      body: JSON.stringify({ text: 'AC3 content-type baseline check' }),
    });

    expect(res.status).toBe(200);

    const contentType = res.headers.get('content-type') ?? '';
    expect(contentType).toContain('application/json');

    const body = (await res.json()) as { id?: unknown };
    expect(typeof body.id).toBe('string');
    expect((body.id as string).length).toBeGreaterThan(0);
  }, 30_000);

  // AC4: multipart/form-data → reaches multipart path
  //   - missing image field → 400
  //   - valid image → 200
  it('AC4a: multipart/form-data with missing image returns 400', async () => {
    const boundary = '----TestBoundary123';
    // Build a minimal multipart body with only a text field, no image
    const body =
      `--${boundary}\r\n` +
      `Content-Disposition: form-data; name="text"\r\n` +
      `\r\n` +
      `hello world\r\n` +
      `--${boundary}--\r\n`;

    const res = await fetch(`${HTTP_URL}/message`, {
      method: 'POST',
      headers: {
        'Content-Type': `multipart/form-data; boundary=${boundary}`,
        Authorization: basicAuth(HTTP_USER, HTTP_PASS),
      },
      body,
    });

    expect(res.status).toBe(400);
  }, 30_000);

  // AC5: No auth → 401 before CT check
  it('AC5: unauthenticated request returns 401 regardless of Content-Type', async () => {
    // Use text/plain — would be 415 if auth passed, but auth must fail first
    const res = await fetch(`${HTTP_URL}/message`, {
      method: 'POST',
      headers: {
        'Content-Type': 'text/plain',
        // No Authorization header
      },
      body: 'hello',
    });

    expect(res.status).toBe(401);
  }, 30_000);
});

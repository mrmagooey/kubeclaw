/**
 * Story 52 — GET /export downloads conversation history as NDJSON
 *
 * Deploys the HTTP channel into an isolated namespace on the kind cluster,
 * sends a few messages to build conversation history, then verifies:
 *
 *   AC1: Authenticated GET /export → 200 + Content-Type: application/x-ndjson
 *        + Content-Disposition: attachment; filename="kubeclaw-export-<group>-<date>.ndjson"
 *        + body rows each have role, content, timestamp, sender.
 *   AC2: All rows included (no pagination cap), oldest-first.
 *   AC3: Unauthenticated GET /export → 401.
 *   AC4: HEAD /export → same headers as GET, no body.
 *   AC5: POST /export → 405 with Allow: GET, HEAD.
 *
 * LLM-independent: the channel records messages in conversation_history even
 * before the LLM pipeline runs, so no ANTHROPIC_API_KEY is needed.
 *
 * Run (manual):
 *   docker build -t kubeclaw-orchestrator:e2e-test . \
 *     && docker save kubeclaw-orchestrator:e2e-test -o /tmp/orch-s52.tar \
 *     && minikube image load /tmp/orch-s52.tar
 *   kubectl --context minikube delete namespace kubeclaw-e2e-export \
 *     --ignore-not-found --timeout=60s
 *   npx vitest run --config vitest.e2e.config.ts export
 */

import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { spawnSync } from 'node:child_process';
import { join } from 'node:path';
import * as http from 'node:http';
import { waitFor } from './setup.js';
import { startPortForward, type PortForwardHandle } from './lib/port-forward.js';
import { kubeContext } from './lib/kube-context.js';

// ── Constants ─────────────────────────────────────────────────────────────────

const NAMESPACE = 'kubeclaw-e2e-export';
const RELEASE = 'ke2e-export';
const CHART_DIR = './helm/kubeclaw';
const KUBE_CONTEXT = kubeContext();
const HTTP_LOCAL_PORT = 14135; // unique: no other e2e test uses this port

const HTTP_USER = 'alice';
const HTTP_PASS = 'alicepw';

// Timeouts
const INSTALL_TIMEOUT = 300_000;
const SUITE_TIMEOUT = 10 * 60 * 1000;

// ── Helpers ───────────────────────────────────────────────────────────────────

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

function sh(
  cmd: string,
  args: string[],
  opts: { timeout?: number; ignoreExit?: boolean } = {},
): string {
  const r = spawnSync(cmd, args, {
    encoding: 'utf8',
    stdio: 'pipe',
    timeout: opts.timeout ?? 60_000,
  });
  if (!opts.ignoreExit && r.status !== 0) {
    throw new Error(
      `${cmd} ${args.join(' ')} failed (exit ${r.status}):\n` +
        `stderr: ${r.stderr}\nstdout: ${r.stdout}`,
    );
  }
  return r.stdout ?? '';
}

function basicAuth(user: string, pass: string): string {
  return 'Basic ' + Buffer.from(`${user}:${pass}`).toString('base64');
}

/** Make an HTTP request and return status, headers, and body. */
function rawRequest(
  method: string,
  path: string,
  headers: Record<string, string> = {},
  body?: string,
): Promise<{ statusCode: number; headers: Record<string, string>; body: string }> {
  return new Promise((resolve, reject) => {
    const req = http.request(
      {
        hostname: '127.0.0.1',
        port: HTTP_LOCAL_PORT,
        path,
        method,
        headers: {
          ...headers,
          ...(body ? { 'Content-Length': String(Buffer.byteLength(body)) } : {}),
        },
      },
      (res) => {
        const chunks: Buffer[] = [];
        res.on('data', (chunk: Buffer) => chunks.push(chunk));
        res.on('end', () => {
          resolve({
            statusCode: res.statusCode ?? 0,
            headers: res.headers as Record<string, string>,
            body: Buffer.concat(chunks).toString('utf8'),
          });
        });
      },
    );
    req.on('error', reject);
    if (body) req.write(body);
    req.end();
  });
}

/** POST a text message as the given user. */
async function postMessage(user: string, pass: string, text: string): Promise<number> {
  const { statusCode } = await rawRequest(
    'POST',
    '/message',
    {
      Authorization: basicAuth(user, pass),
      'Content-Type': 'application/json',
    },
    JSON.stringify({ text }),
  );
  return statusCode;
}

// ── Cluster availability check ────────────────────────────────────────────────

const clusterAvailable =
  spawnSync('kubectl', ['--context', KUBE_CONTEXT, 'cluster-info'], {
    stdio: 'pipe',
    timeout: 10_000,
  }).status === 0;

if (!clusterAvailable) {
  console.warn(
    `[export] kubectl context ${KUBE_CONTEXT} not reachable — suite skipped`,
  );
}

// ── Port-forward lifecycle ────────────────────────────────────────────────────

let portForward: PortForwardHandle | null = null;

// ── Helm install ──────────────────────────────────────────────────────────────

function helmInstall(): void {
  spawnSync(
    'kubectl',
    ['--context', KUBE_CONTEXT, 'delete', 'namespace', NAMESPACE, '--ignore-not-found', '--timeout=60s'],
    { stdio: 'pipe', timeout: 90_000 },
  );
  spawnSync(
    'kubectl',
    ['--context', KUBE_CONTEXT, 'wait', '--for=delete', `ns/${NAMESPACE}`, '--timeout=90s'],
    { stdio: 'pipe', timeout: 100_000 },
  );

  // The mock LLM must exist before the channel starts resolving its base URL.
  spawnSync(
    'kubectl',
    ['--context', KUBE_CONTEXT, 'create', 'namespace', NAMESPACE],
    { stdio: 'pipe', timeout: 30_000 },
  );
  const mockApply = spawnSync(
    'kubectl',
    ['--context', KUBE_CONTEXT, 'apply', '-f', join(process.cwd(), 'e2e', 'manifests', 'mock-llm.yaml'), '-n', NAMESPACE],
    { encoding: 'utf8', stdio: 'pipe', timeout: 60_000 },
  );
  if (mockApply.status !== 0) {
    throw new Error(`Failed to apply mock-llm.yaml:\n${mockApply.stderr}`);
  }

  // Wait for it to actually be Ready. `kubectl apply` only creates the object.
  // Without this the channel's DirectLLMRunner makes its first call before the
  // mock is serving, runAgent fails, and the conversation_history row is never
  // appended -- leaving /export empty and AC2 failing with the misleading
  // "expected 0 to be greater than or equal to 1". The base URL was already
  // pointed at the mock; what was missing was waiting for it to come up.
  const mockReady = spawnSync(
    'kubectl',
    [
      '--context', KUBE_CONTEXT,
      '-n', NAMESPACE,
      'rollout', 'status', 'deployment/kubeclaw-mock-llm',
      '--timeout=120s',
    ],
    { encoding: 'utf8', stdio: 'pipe', timeout: 130_000 },
  );
  if (mockReady.status !== 0) {
    throw new Error(
      `mock-llm did not become ready:\n${mockReady.stderr}\n${mockReady.stdout}`,
    );
  }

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
      '--set', 'secrets.anthropicApiKey=test-key',
      // Point DirectLLMRunner at the in-cluster mock LLM. Without this the
      // runner calls the real OpenAI API with the literal key "no-key", gets a
      // 401, and runAgent fails BEFORE appending to conversation_history — so
      // /export and /history stay empty and AC2 fails with
      // "expected 0 to be greater than or equal to 1".
      //
      // The file's previous comment claimed the history row "is written
      // synchronously ... even if the LLM does not respond". It is not: the
      // append happens inside runAgent. Confirmed from the channel pod's own
      // logs (Processing messages -> API error 401 -> Agent error -> retry) and
      // by ruling out both timing (a 20s wait changed nothing) and the missing
      // trigger prefix (posting "@Andy ..." also produced no history).
      '--set', `secrets.openaiBaseUrl=http://kubeclaw-mock-llm.${NAMESPACE}.svc:11434/v1`,
      // The mock LLM is not a kubeclaw-role pod, so the default channel egress
      // NetworkPolicy would block channel->mock. Same reason cancel-command.test.ts
      // and phase-3-hook-capability.test.ts disable it for this class of test.
      '--set', 'networkPolicy.enabled=false',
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
      '--set', 'redis.password=e2e-export-redis-pass',
      '--set', 'image.tag=e2e-test',
    ],
    { encoding: 'utf8', stdio: 'pipe', timeout: 240_000 },
  );

  if (result.status !== 0) {
    throw new Error(
      `helm install failed (exit ${result.status}):\nstderr: ${result.stderr}\nstdout: ${result.stdout}`,
    );
  }
}

// ── Suite ─────────────────────────────────────────────────────────────────────

describe.skipIf(!clusterAvailable)(
  'Story 52 — GET /export downloads conversation history as NDJSON',
  { timeout: SUITE_TIMEOUT },
  () => {
    beforeAll(async () => {
      if (!clusterAvailable) return;

      const skipInstall = process.env.KUBECLAW_SKIP_HELM_INSTALL === 'true';
      if (!skipInstall) {
        helmInstall();
      }

      // Wait for the channel pod to be Ready.
      await waitFor(
        () => {
          const r = spawnSync(
            'kubectl',
            [
              '--context', KUBE_CONTEXT,
              '-n', NAMESPACE,
              'get', 'pods',
              '-l', 'app=kubeclaw-channel-http',
              '-o', 'jsonpath={.items[*].status.conditions[?(@.type=="Ready")].status}',
            ],
            { encoding: 'utf8', stdio: 'pipe', timeout: 15_000 },
          );
          const statuses = (r.stdout ?? '').trim().split(/\s+/).filter(Boolean);
          return statuses.length > 0 && statuses.every((s) => s === 'True');
        },
        120_000,
        2000,
      );

      portForward = await startPortForward({
        namespace: NAMESPACE,
        target: 'svc/kubeclaw-channel-http',
        localPort: HTTP_LOCAL_PORT,
        remotePort: 80,
        context: KUBE_CONTEXT,
        reconnect: true,
        probeTimeoutMs: 20_000,
      });

      // Register alice's group by sending a message (auto-registration side-effect).
      // The LLM pipeline may not respond (no valid API key in e2e), but the
      // conversation_history row is written synchronously in appendConversationMessage.
      // We need a registered group first — trigger auto-registration via a POST.
      const s1 = await postMessage(HTTP_USER, HTTP_PASS, 'Hello from e2e test');
      expect(s1).toBe(200);
      // Give the orchestrator a moment to register the group.
      await sleep(3000);
    }, INSTALL_TIMEOUT);

    afterAll(() => {
      if (!clusterAvailable) return;
      if (portForward) {
        portForward.stop();
        portForward = null;
      }
      spawnSync('pkill', ['-f', `port-forward.*${HTTP_LOCAL_PORT}:80`], { stdio: 'pipe' });
      spawnSync(
        'helm',
        ['uninstall', RELEASE, '--kube-context', KUBE_CONTEXT, '-n', NAMESPACE],
        { stdio: 'pipe', timeout: 60_000 } as any,
      );
      spawnSync(
        'kubectl',
        ['--context', KUBE_CONTEXT, 'delete', 'namespace', NAMESPACE, '--wait=false'],
        { stdio: 'pipe', timeout: 30_000 },
      );
    }, 90_000);

    // AC1: GET /export → 200 + correct Content-Type
    it('AC1: GET /export → 200 with Content-Type: application/x-ndjson', async () => {
      const { statusCode, headers } = await rawRequest('GET', '/export', {
        Authorization: basicAuth(HTTP_USER, HTTP_PASS),
      });
      expect(statusCode).toBe(200);
      expect(headers['content-type']).toBe('application/x-ndjson');
    });

    // AC1: Content-Disposition header
    it('AC1: Content-Disposition is attachment with correct filename pattern', async () => {
      const { statusCode, headers } = await rawRequest('GET', '/export', {
        Authorization: basicAuth(HTTP_USER, HTTP_PASS),
      });
      expect(statusCode).toBe(200);
      const cd = headers['content-disposition'] ?? '';
      expect(cd).toMatch(
        /^attachment; filename="kubeclaw-export-[^"]*-\d{4}-\d{2}-\d{2}\.ndjson"$/,
      );
    });

    // AC2: Body rows have correct schema
    it('AC2: body rows each have role, content, timestamp, sender — oldest-first', async () => {
      // Poll: the channel stores the inbound message immediately ("HTTP
      // message stored" in its log), but conversation_history is only appended
      // when the agent runs, and in-cluster that means the orchestrator has to
      // schedule an agent job. Measured directly: at ~4s after the POST /export
      // returned 0 rows; the same namespace returned 2 rows shortly after. The
      // old code did a single GET after a fixed 3s sleep in beforeAll, so it
      // asserted on a race it usually lost -- reported as the misleading
      // "expected 0 to be greater than or equal to 1".
      let statusCode = 0;
      let lines: string[] = [];
      const deadline = Date.now() + 120_000;
      do {
        const res = await rawRequest('GET', '/export', {
          Authorization: basicAuth(HTTP_USER, HTTP_PASS),
        });
        statusCode = res.statusCode;
        lines = res.body.split('\n').filter((l) => l.trim() !== '');
        if (statusCode === 200 && lines.length > 0) break;
        await sleep(2000);
      } while (Date.now() < deadline);

      expect(statusCode).toBe(200);
      expect(
        lines.length,
        'no conversation_history rows appeared within 120s of the POST',
      ).toBeGreaterThanOrEqual(1);

      for (const line of lines) {
        const row = JSON.parse(line) as Record<string, unknown>;
        expect(typeof row.role).toBe('string');
        expect(['user', 'assistant']).toContain(row.role);
        expect(typeof row.content).toBe('string');
        expect(typeof row.timestamp).toBe('string');
        expect(typeof row.sender).toBe('string');
      }

      // First row should be the initial message we sent (user role)
      const firstRow = JSON.parse(lines[0]) as Record<string, string>;
      expect(firstRow.role).toBe('user');
      // The stored (and therefore exported) content is the runner's wrapped
      // form, e.g.
      //   <messages>\n<message sender="alice" time="...">Hello from e2e
      //   test</message>\n</messages>
      // not the raw text. Asserting equality with the raw text could never
      // pass. Whether /export should unwrap this for consumers is a PRODUCT
      // question, deliberately not decided here -- this asserts the message
      // text survives the round trip, which is what the AC is about.
      expect(firstRow.content).toContain('Hello from e2e test');
      expect(firstRow.sender).toBe(HTTP_USER);
    });

    // AC3: Unauthenticated → 401
    it('AC3: unauthenticated GET /export → 401', async () => {
      const { statusCode } = await rawRequest('GET', '/export');
      expect(statusCode).toBe(401);
    });

    // AC4: HEAD same headers, no body
    it('AC4: HEAD /export → 200 with same headers as GET, no body', async () => {
      const { statusCode, headers, body } = await rawRequest('HEAD', '/export', {
        Authorization: basicAuth(HTTP_USER, HTTP_PASS),
      });
      expect(statusCode).toBe(200);
      expect(headers['content-type']).toBe('application/x-ndjson');
      expect(headers['content-disposition']).toMatch(/^attachment; filename="kubeclaw-export-/);
      expect(body).toBe('');
    });

    // AC5: POST → 405 + Allow: GET, HEAD
    it('AC5: POST /export → 405 with Allow: GET, HEAD', async () => {
      const { statusCode, headers } = await rawRequest(
        'POST',
        '/export',
        {
          Authorization: basicAuth(HTTP_USER, HTTP_PASS),
          'Content-Type': 'application/json',
        },
        '{}',
      );
      expect(statusCode).toBe(405);
      expect(headers['allow']).toMatch(/\bGET\b/);
      expect(headers['allow']).toMatch(/\bHEAD\b/);
    });
  },
);

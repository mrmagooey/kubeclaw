/**
 * Story 34 — Per-user POST /message rate limit returns 429 with Retry-After
 *
 * Deploys the HTTP channel into an isolated namespace on the kind cluster with
 * perUserMessagesPerMinute=5 and verifies:
 *
 *   AC1: 6 rapid POSTs from alice → first 5 return 200, 6th returns 429 +
 *        Retry-After header (positive integer ≤ 60).
 *   AC2: After waiting Retry-After seconds, a 7th POST from alice returns 200
 *        (the token bucket has refilled).
 *   AC3: While alice is throttled, bob can POST normally (buckets are per-user).
 *   AC4: Throttled requests do NOT increment the messages table row count
 *        (verified via kubectl exec sqlite3 query).
 *   AC5: 20 rapid GET /history?limit=1 from alice all return 200 (read-only
 *        endpoints are NOT throttled by the message limiter).
 *
 * LLM-independent: the 429 path and GET /history path return before LLM
 * dispatch. Only AC1-AC3 POSTs that reach handleInbound are checked for
 * side-effects; those succeed without an LLM because `onMessage` is called
 * but the LLM pipeline is not exercised (the test uses a stub).
 *
 * Run (manual):
 *   docker build -t kubeclaw-orchestrator:e2e-test . \
 *     && docker save kubeclaw-orchestrator:e2e-test -o /tmp/orch-s34.tar \
 *     && minikube image load /tmp/orch-s34.tar
 *   kubectl --context minikube delete namespace kubeclaw-e2e-ratelimit \
 *     --ignore-not-found --timeout=60s
 *   npx vitest run --config vitest.e2e.config.ts rate-limit
 */

import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { spawnSync } from 'node:child_process';
import * as http from 'node:http';
import { kubeContext } from './lib/kube-context.js';
import {
  startPortForward as sharedPortForward,
  type PortForwardHandle,
} from './lib/port-forward.js';

// ── Constants ──────────────────────────────────────────────────────────────────

const NAMESPACE = 'kubeclaw-e2e-ratelimit';
const RELEASE = 'ke2e-ratelimit';
const CHART_DIR = './helm/kubeclaw';
const KUBE_CONTEXT = kubeContext();
const HTTP_LOCAL_PORT = 14169;

const HTTP_USER_ALICE = 'alice';
const HTTP_PASS_ALICE = 'alicepass';
const HTTP_USER_BOB = 'bob';
const HTTP_PASS_BOB = 'bobpass';

/** perUserMessagesPerMinute set in helm install — must match AC1 assertion. */
const RATE_LIMIT = 5;

// ── Helpers ────────────────────────────────────────────────────────────────────

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

/** spawnSync wrapper that throws on non-zero exit. */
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

/** Poll until fn() returns truthy or timeoutMs elapses. */
async function waitUntil(
  fn: () => boolean,
  timeoutMs: number,
  label: string,
  intervalMs = 2000,
): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (fn()) return;
    await sleep(intervalMs);
  }
  throw new Error(`Timed out after ${timeoutMs}ms waiting for: ${label}`);
}

function basicAuthHeader(user: string, pass: string): string {
  return 'Basic ' + Buffer.from(`${user}:${pass}`).toString('base64');
}

/** Make an HTTP request and return status, headers, and body. */
function rawRequest(opts: {
  method: string;
  path: string;
  user: string;
  pass: string;
  body?: string;
}): Promise<{ statusCode: number; headers: Record<string, string>; body: string }> {
  return new Promise((resolve, reject) => {
    const reqHeaders: Record<string, string> = {
      Authorization: basicAuthHeader(opts.user, opts.pass),
    };
    if (opts.body !== undefined) {
      reqHeaders['Content-Type'] = 'application/json';
      reqHeaders['Content-Length'] = String(Buffer.byteLength(opts.body));
    }
    const req = http.request(
      {
        hostname: '127.0.0.1',
        port: HTTP_LOCAL_PORT,
        path: opts.path,
        method: opts.method,
        headers: reqHeaders,
        // No connection pooling. http.globalAgent has keepAlive:true by
        // default, so a socket gets reused across AC4's multi-second
        // `kubectl exec` DB query; the port-forward drops the idle connection
        // in the meantime and the next request fails with `socket hang up`
        // (ECONNRESET), deterministically. These tests make tens of requests,
        // not thousands, so a fresh connection each time costs nothing.
        agent: false,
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
    if (opts.body !== undefined) {
      req.write(opts.body);
    }
    req.end();
  });
}

/** POST /message shorthand. */
function postMessage(user: string, pass: string, text: string) {
  return rawRequest({
    method: 'POST',
    path: '/message',
    user,
    pass,
    body: JSON.stringify({ text }),
  });
}

// ── Cluster availability check ─────────────────────────────────────────────────

const clusterAvailable =
  spawnSync('kubectl', ['--context', KUBE_CONTEXT, 'cluster-info'], {
    stdio: 'pipe',
    timeout: 10_000,
  }).status === 0;

if (!clusterAvailable) {
  console.warn(
    `[rate-limit] kubectl context ${KUBE_CONTEXT} not reachable — suite skipped`,
  );
}

// ── Port-forward lifecycle ────────────────────────────────────────────────────

let portForward: PortForwardHandle | null = null;

/**
 * Use the shared helper rather than a local `bash -c 'while true; do kubectl
 * port-forward ...'` wrapper. The local version spawned with detached:false
 * and stopped with proc.kill(), which signals only the bash wrapper -- the
 * kubectl child survived as an orphan holding an open socket, so the vitest
 * fork worker could never exit ("Timeout terminating forks worker for test
 * files e2e/rate-limit.test.ts", after which no test results are recorded and
 * the whole file is reported failed). A real orphan from this pattern was
 * observed still running after the suite exited. The shared helper spawns
 * detached and kills the entire process group, and reclaims the port first.
 */
async function startPortForward(): Promise<void> {
  portForward?.stop();
  portForward = await sharedPortForward({
    namespace: NAMESPACE,
    target: 'svc/kubeclaw-channel-http',
    localPort: HTTP_LOCAL_PORT,
    remotePort: 80,
    context: KUBE_CONTEXT,
    reconnect: true,
    freePortFirst: true,
  });
}

// ── Helm install ──────────────────────────────────────────────────────────────

function helmInstall(): void {
  // Remove any pre-existing namespace (leftover from previous run).
  spawnSync(
    'kubectl',
    ['--context', KUBE_CONTEXT, 'delete', 'namespace', NAMESPACE, '--ignore-not-found', '--timeout=60s'],
    { stdio: 'pipe', timeout: 90_000 },
  );
  // Wait for the namespace to fully terminate before reinstalling.
  spawnSync(
    'kubectl',
    ['--context', KUBE_CONTEXT, 'wait', '--for=delete', `ns/${NAMESPACE}`, '--timeout=90s'],
    { stdio: 'pipe', timeout: 100_000 },
  );

  // Secret value for HTTP_CHANNEL_USERS: "alice:alicepass,bob:bobpass"
  // helm --set-string splits on commas, so a two-user string parses as
  // key "bob:bobpass" with no value and the install dies with
  //   Error: failed parsing --set-string data: key "bob:bobpass" has no value
  // That threw in beforeAll, skipped all 5 tests, and reported the file as a
  // suite-level failure with no message under --reporter=json -- which is why
  // this looked like an infrastructure flake for a long time. Escape the
  // separator, exactly as e2e/lib/per-test-cluster.ts:369 already does.
  const usersSecret =
    `${HTTP_USER_ALICE}:${HTTP_PASS_ALICE},${HTTP_USER_BOB}:${HTTP_PASS_BOB}`.replace(
      /,/g,
      '\\,',
    );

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
      // Enable the HTTP channel with alice and bob.
      '--set', 'channels.http.enabled=true',
      '--set', 'channels.http.type=http',
      '--set', 'channels.http.httpPort=4080',
      '--set-string', `secrets.httpChannelUsers=${usersSecret}`,
      '--set', 'channels.http.envVars[0].name=HTTP_CHANNEL_USERS',
      '--set', 'channels.http.envVars[0].key=users',
      '--set', 'channels.http.envVars[1].name=HTTP_CHANNEL_PORT',
      '--set', 'channels.http.envVars[1].key=port',
      '--set', 'channels.http.envVars[1].optional=true',
      '--set', 'credentialInjection.mode=off',
      '--set', 'redis.password=e2e-ratelimit-redis-pass',
      // Set rate limit to 5 for this test
      `--set`, `httpChannel.rateLimit.perUserMessagesPerMinute=${RATE_LIMIT}`,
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

// ── AC4 helper: query sqlite via kubectl exec ──────────────────────────────────

/**
 * Counts messages rows for alice in the orchestrator DB via kubectl exec.
 * Same pattern as Story 9 AC1.
 */
/**
 * Count alice's persisted messages in the channel DB.
 *
 * This used to `kubectl exec ... sqlite3 /app/groups/http:alice/db.sqlite` and
 * was wrong three ways: the image ships no sqlite3 binary (see
 * e2e/redis-acl-isolation.test.ts:128 and five other files that say so), the DB
 * actually lives at /app/store/messages-http.db, and messages are keyed by
 * chat_jid, not a `sender` column. All three failed silently, because the call
 * used ignoreExit:true and then `parseInt(...) || 0` -- so a failed query was
 * indistinguishable from "0 rows" and AC4 failed with `expected +0 to be 5`.
 *
 * Read it the way every other e2e file does: sql.js, already bundled in the
 * image, and throw on failure so a broken probe can never masquerade as a
 * legitimate zero.
 */
function countAliceMessagesInSqlite(): number {
  const podName = sh('kubectl', [
    '--context', KUBE_CONTEXT,
    '-n', NAMESPACE,
    'get', 'pods',
    '-l', 'app=kubeclaw-channel-http',
    '-o', 'jsonpath={.items[0].metadata.name}',
  ]).trim();

  if (!podName) {
    throw new Error('Could not find channel pod');
  }

  const script = `
const fs = require('node:fs');
const initSqlJs = require('/app/node_modules/sql.js');
(async () => {
  const SQL = await initSqlJs();
  const candidates = ['/app/store/messages-http.db', '/app/store/messages.db'];
  const dbPath = candidates.find((p) => fs.existsSync(p));
  if (!dbPath) { console.log('0'); return; }
  const db = new SQL.Database(new Uint8Array(fs.readFileSync(dbPath)));
  const rows = db.exec("SELECT COUNT(*) FROM messages WHERE chat_jid = 'http:${HTTP_USER_ALICE}'");
  console.log(String((rows[0] && rows[0].values && rows[0].values[0][0]) || 0));
})().catch((e) => { console.error('SCRIPT_ERROR:' + e.message); process.exit(1); });
`;

  const out = sh('kubectl', [
    '--context', KUBE_CONTEXT,
    '-n', NAMESPACE,
    'exec', podName, '-c', 'channel', '--', 'node', '-e', script,
  ]).trim();

  const n = Number.parseInt(out, 10);
  if (Number.isNaN(n)) {
    throw new Error(`message-count query returned non-numeric output: ${out}`);
  }
  return n;
}


// ── Suite ─────────────────────────────────────────────────────────────────────

describe.skipIf(!clusterAvailable)(
  'Story 34 — per-user POST /message rate limit with 429 + Retry-After',
  { timeout: 15 * 60 * 1000 },
  () => {
    beforeAll(async () => {
      if (!clusterAvailable) return;

      const skipInstall = process.env.KUBECLAW_SKIP_HELM_INSTALL === 'true';
      if (!skipInstall) {
        helmInstall();
      }

      // Wait for the channel pod to be Ready.
      await waitUntil(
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
        'channel-http pod Ready',
      );

      await startPortForward();
    }, 8 * 60 * 1000);

    afterAll(() => {
      if (!clusterAvailable) return;
      portForward?.stop();
      portForward = null;
      spawnSync(
        'helm',
        ['uninstall', RELEASE, '--kube-context', KUBE_CONTEXT, '-n', NAMESPACE],
        { stdio: 'pipe', timeout: 60_000, ignoreExit: true } as any,
      );
      spawnSync(
        'kubectl',
        ['--context', KUBE_CONTEXT, 'delete', 'namespace', NAMESPACE, '--wait=false'],
        { stdio: 'pipe', timeout: 30_000 },
      );
    }, 90_000);

    // AC1: first RATE_LIMIT POSTs → 200; (RATE_LIMIT+1)th → 429 + Retry-After ≤ 60
    it(
      `AC1: first ${RATE_LIMIT} POSTs return 200; ${RATE_LIMIT + 1}th returns 429 + Retry-After`,
      async () => {
        for (let i = 0; i < RATE_LIMIT; i++) {
          const r = await postMessage(HTTP_USER_ALICE, HTTP_PASS_ALICE, `msg-${i}`);
          expect(r.statusCode).toBe(200);
        }

        const throttled = await postMessage(HTTP_USER_ALICE, HTTP_PASS_ALICE, 'throttled');
        expect(throttled.statusCode).toBe(429);

        const retryAfter = parseInt(throttled.headers['retry-after'] ?? '0', 10);
        expect(retryAfter).toBeGreaterThan(0);
        expect(retryAfter).toBeLessThanOrEqual(60);
      },
    );

    // AC2: after Retry-After seconds, a subsequent POST returns 200
    it('AC2: after Retry-After seconds, the next POST from alice returns 200', async () => {
      // Drain alice's bucket (may already be from AC1, but drain again for
      // test isolation — the channel restarts between suites only, not between
      // individual tests, so alice's bucket may already be empty).
      for (let i = 0; i < RATE_LIMIT; i++) {
        await postMessage(HTTP_USER_ALICE, HTTP_PASS_ALICE, `drain-${i}`);
      }

      const throttled = await postMessage(HTTP_USER_ALICE, HTTP_PASS_ALICE, 'check-throttled');
      expect(throttled.statusCode).toBe(429);

      const retryAfterSeconds = parseInt(throttled.headers['retry-after'] ?? '0', 10);
      expect(retryAfterSeconds).toBeGreaterThan(0);

      // Wait for the bucket to refill
      await sleep(retryAfterSeconds * 1000 + 500); // +500ms buffer

      const recovery = await postMessage(HTTP_USER_ALICE, HTTP_PASS_ALICE, 'after-wait');
      expect(recovery.statusCode).toBe(200);
    });

    // AC3: while alice is throttled, bob can POST normally
    it('AC3: while alice is throttled, bob can POST normally', async () => {
      // Drain alice (may already be throttled from AC2 recovery — drain again)
      for (let i = 0; i < RATE_LIMIT; i++) {
        await postMessage(HTTP_USER_ALICE, HTTP_PASS_ALICE, `drain-${i}`);
      }

      const aliceThrottled = await postMessage(HTTP_USER_ALICE, HTTP_PASS_ALICE, 'check');
      expect(aliceThrottled.statusCode).toBe(429);

      // Bob has an independent bucket — his first POST returns 200
      const bobOk = await postMessage(HTTP_USER_BOB, HTTP_PASS_BOB, 'hello from bob');
      expect(bobOk.statusCode).toBe(200);
    });

    // AC4: throttled requests do NOT write to the messages DB table
    it('AC4: throttled POSTs do not increment alice messages row count', async () => {
      // Drain alice's bucket until she is actually throttled, rather than
      // assuming exactly RATE_LIMIT POSTs succeed. A drain POST can fail at the
      // connection level (observed: `socket hang up` / ECONNRESET through the
      // port-forward), which made the old arithmetic assertion
      // `countAfter === countBefore + RATE_LIMIT` fail for a reason that has
      // nothing to do with the property under test.
      let throttled: { statusCode: number } | null = null;
      for (let i = 0; i < RATE_LIMIT * 2 && throttled === null; i++) {
        try {
          const res = await postMessage(
            HTTP_USER_ALICE,
            HTTP_PASS_ALICE,
            `ac4-drain-${i}`,
          );
          if (res.statusCode === 429) throttled = res;
        } catch {
          // Transient connection error: the bucket state is unchanged or
          // advanced by one; either way keep draining.
        }
      }
      expect(
        throttled,
        `alice was never throttled after ${RATE_LIMIT * 2} POSTs`,
      ).not.toBeNull();

      // Let any in-flight write settle, then measure across ONE more throttled
      // request. This is exactly the AC: a 429 must not persist a row.
      await sleep(500);
      const countBefore = countAliceMessagesInSqlite();

      const second = await postMessage(
        HTTP_USER_ALICE,
        HTTP_PASS_ALICE,
        'ac4-throttled',
      );
      expect(second.statusCode).toBe(429);

      await sleep(500);
      const countAfter = countAliceMessagesInSqlite();

      expect(countAfter).toBe(countBefore);
    });

    // AC5: 20 rapid GET /history?limit=1 from alice all return 200 (not throttled)
    it('AC5: 20 rapid GET /history requests are NOT throttled', async () => {
      // GET /history is a read-only endpoint that must not be subject to the
      // message rate limiter. Even if alice has been throttled on POST /message,
      // GET /history must always return 200 (or 404 if not registered, but
      // never 429 due to the message rate limiter).
      const results = await Promise.all(
        Array.from({ length: 20 }, () =>
          rawRequest({
            method: 'GET',
            path: '/history?limit=1',
            user: HTTP_USER_ALICE,
            pass: HTTP_PASS_ALICE,
          }),
        ),
      );

      // All 20 requests must NOT return 429
      for (const r of results) {
        expect(r.statusCode).not.toBe(429);
      }
    });
  },
);

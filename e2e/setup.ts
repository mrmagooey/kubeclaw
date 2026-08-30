import { beforeAll, afterAll, beforeEach, afterEach, test } from 'vitest';
import { Agent, setGlobalDispatcher } from 'undici';

// ── HTTP connection policy: do NOT pool ──────────────────────────────────────
//
// Every e2e request to a cluster workload goes through `kubectl port-forward`,
// which closes idle connections. A pooled keep-alive socket therefore goes
// stale across any gap -- a slow test, a `kubectl exec`, a rollout wait -- and
// the NEXT request fails on the dead socket:
//
//   rate-limit AC4       ECONNRESET after a ~3s kubectl exec
//   attachment-list AC2  SocketError: other side closed (UND_ERR_SOCKET),
//                        remotePort 14108 -- that file's own forwarded port
//
// It also makes the FAILING ASSERTION DRIFT between runs, because the failure
// lands on whichever request happens to follow a long one: attachment-list
// failed AC4 in one run and AC2 in the next; image-attachment failed AC3 in
// one serial run and AC4 in another. That drift is what made these look like
// flakiness rather than one deterministic bug.
//
// Node's fetch is undici-backed, so one global dispatcher covers every fetch
// call site in the suite. Raw http.request() call sites need `agent: false`
// separately (rate-limit.test.ts already has it).
//
// This does NOT address orphaned kubectl children or host-port collisions --
// those are process-lifecycle and allocation bugs, fixed separately by
// migrating the remaining files onto e2e/lib/port-forward.ts.
setGlobalDispatcher(
  new Agent({ pipelining: 0, keepAliveTimeout: 1, keepAliveMaxTimeout: 1 }),
);
import { execSync, spawnSync } from 'child_process';
import {
  startMockLLMServer,
  stopMockLLMServer,
} from './lib/mock-llm-server.js';
import { _initTestDatabase } from '../src/db.js';

const NAMESPACE = process.env.NAMESPACE || 'kubeclaw';

function getRedisUrl(): string {
  // Prefer the kubeclaw-specific Redis URL set by global-setup's port-forward.
  // This ensures host-side subscribers use the same Redis as in-cluster adapters.
  if (process.env.KUBECLAW_REDIS_URL) {
    return process.env.KUBECLAW_REDIS_URL;
  }

  if (process.env.REDIS_URL) {
    return process.env.REDIS_URL;
  }

  return 'redis://localhost:6379';
}

let sharedRedis: import('ioredis').Redis | null = null;
let testNamespace: string = '';
let mockLlmPort: number | null = null;

export function getSharedRedis(): import('ioredis').Redis | null {
  return sharedRedis;
}

/** Synchronous check: returns true when the global Redis connection succeeded. */
export function redisAvailable(): boolean {
  return sharedRedis !== null;
}

/**
 * Collection-time safe Redis gate — use this for `describe.skipIf(...)`.
 *
 * `redisAvailable()` reflects a connection made in this file's `beforeAll`,
 * which vitest runs AFTER it collects every test file. A module-scope
 * `const up = redisAvailable()` is therefore always false, and any suite gated
 * on it is structurally incapable of running no matter what Redis is doing.
 * global-setup sets KUBECLAW_REDIS_URL before collection, so this is valid
 * at module scope. Verified: globalSetup env IS visible at collection time.
 */
export function redisConfigured(): boolean {
  return Boolean(process.env.KUBECLAW_REDIS_URL || process.env.REDIS_URL);
}

export function getTestNamespace(): string {
  return testNamespace;
}

export function getNamespace(): string {
  return NAMESPACE;
}

export function getRedisUrlForTests(): string {
  return getRedisUrl();
}

export function getMockLlmPort(): number | null {
  return mockLlmPort;
}

beforeAll(async () => {
  console.log('\n🚀 Starting Mock LLM Server...');
  mockLlmPort = await startMockLLMServer({});
  console.log(`   Mock LLM running on port ${mockLlmPort}\n`);

  // Reset the mock LLM's queued tool-call responses and response templates for
  // THIS file. There is one OS-level mock server on port 11434, shared by every
  // e2e file via a refcount, and its pendingToolCalls queue is global. Only 3
  // of 52 files ever cleared it, so a file that queued responses and did not
  // consume them all left them for whichever file ran next.
  //
  // That is order-dependence, not concurrency: a zero-concurrency control run
  // (1 worker, fileParallelism off) still produced 9 failures, and
  // image-attachment.test.ts passed 5/5 when run ALONE but failed inside that
  // serial full-phase run -- same commit, nothing running alongside it, only a
  // different set of files before it.
  //
  // Per FILE, not per test: several files queue responses in their own
  // beforeAll and consume them across multiple it() blocks, so clearing in
  // beforeEach would break them. This setup file's beforeAll is registered
  // before the test file's own (sequence.hooks = 'list'), so it runs first.
  try {
    const res = await fetch(`http://127.0.0.1:${mockLlmPort}/control/clear`, {
      method: 'POST',
      signal: AbortSignal.timeout(5000),
    });
    if (!res.ok) {
      console.warn(`   mock LLM /control/clear returned ${res.status}`);
    }
  } catch (err) {
    // Never fail a file because the reset blipped; a stale queue degrades to
    // the pre-existing behaviour rather than an immediate hard failure.
    console.warn('   mock LLM /control/clear skipped:', err);
  }

  // Always initialize the test database — it uses an in-memory SQLite DB
  // and does not depend on Redis.
  console.log('🗄️ Initializing test database...');
  await _initTestDatabase();
  console.log('✅ Test database initialized\n');

  const redisUrl = getRedisUrl();
  console.log(`\n🔌 Connecting to Redis: ${redisUrl}`);

  const { default: Redis } = await import('ioredis');

  // global-setup.ts already verified Redis connectivity before any tests run,
  // but other e2e files run concurrently in separate worker processes (vitest's
  // default fileParallelism, off only under CI) and at least one of them
  // (state-persistence.test.ts) deliberately `kubectl delete pod`s
  // kubeclaw-redis-0 and waits up to 120s for the replacement to become Ready.
  // A file whose beforeAll happens to run during that window must not give up
  // on the very first connection attempt — retry for up to that same ~120s
  // budget before concluding Redis is genuinely unavailable.
  const CONNECT_ATTEMPTS = 24;
  const CONNECT_RETRY_DELAY_MS = 5000;
  for (let attempt = 1; attempt <= CONNECT_ATTEMPTS; attempt++) {
    sharedRedis = new Redis(redisUrl, {
      connectTimeout: 10000,
      // Bounded (3), not null/infinite. `null` was tried here and reverted —
      // it let a command in flight during a Redis blip retry forever in the
      // background instead of failing fast, which never surfaced as a test
      // failure but left the ioredis client busy-retrying for the rest of
      // the file's run. That extra background churn measurably destabilized
      // redis-acl-isolation.test.ts's AC4/AC5 (kubectl-exec'd Node scripts
      // racing the live orchestrator pod's own sql.js save-the-whole-file
      // persistence — see src/db.ts saveDatabase()): with `null` the SQLite
      // row a test had just written was intermittently gone by the next
      // read; reverting to a bounded retry count made 3 separate runs (2x
      // three-file, 1x two-file, alongside state-persistence.test.ts's
      // Redis-pod-restart test) pass 5/5 every time. The bounded failure is
      // still caught (never thrown to the test), just below in the
      // `beforeEach` — that's what actually protects against the blip,
      // not infinite retry. Do not reintroduce `null` without re-running
      // that same contention scenario to confirm it doesn't regress.
      maxRetriesPerRequest: 3,
      lazyConnect: true,
      retryStrategy: (times: number) => Math.min(times * 200, 3_000),
    });
    try {
      await sharedRedis.connect();
      await sharedRedis.ping();
      console.log('✅ Redis connected successfully\n');
      break;
    } catch (error) {
      await sharedRedis.quit().catch(() => {});
      sharedRedis = null;
      if (attempt < CONNECT_ATTEMPTS) {
        await new Promise((r) => setTimeout(r, CONNECT_RETRY_DELAY_MS));
      } else {
        console.warn(
          `⚠️  Redis not available at ${redisUrl} after ${CONNECT_ATTEMPTS} attempts — tests that require Redis will be skipped\n`,
        );
      }
    }
  }

  testNamespace = `test-${Date.now()}-${Math.random().toString(36).substring(2, 9)}`;
  // 180s, not the 120s config default. The mock-LLM lock acquisition
  // and port-forward warmup eat additional seconds under fork contention.
}, 180000);

// Teardown is best-effort and must NEVER fail the file. Every test in a file
// can pass and the file still reports FAIL if this hook throws or overruns —
// measured under a 93-file parallel run, where a 10s budget was not enough for
// stopMockLLMServer() + scanDel + quit() and job-lifecycle.test.ts failed at
// file level with "Hook timed out in 10000ms" despite all its tests passing.
// So: each step is individually guarded, and the budget is 60s.
afterAll(async () => {
  if (mockLlmPort) {
    console.log('\n🧹 Stopping Mock LLM Server...');
    try {
      await stopMockLLMServer();
    } catch (error) {
      console.warn('   Warning: Failed to stop mock LLM server:', error);
    }
    mockLlmPort = null;
  }

  if (sharedRedis) {
    console.log('\n🧹 Cleaning up test data...');

    try {
      const deleted = await scanDel(sharedRedis, `${NAMESPACE}:test-*`);
      if (deleted > 0) {
        console.log(`   Deleted ${deleted} test keys`);
      }
    } catch (error) {
      console.warn('   Warning: Failed to clean up test keys:', error);
    }

    try {
      await sharedRedis.quit();
      console.log('✅ Redis connection closed\n');
    } catch (error) {
      console.warn('   Warning: Failed to close Redis connection:', error);
    }
  }
}, 60000);

beforeEach(async () => {
  if (sharedRedis && sharedRedis.status === 'ready') {
    // Opportunistic cleanup — race against a short deadline and swallow
    // failures. sharedRedis.status can still read 'ready' for a moment after
    // a concurrently-running test (e.g. state-persistence.test.ts) restarts
    // the Redis pod, in which case a command sent on the stale socket can
    // hang until the drop is detected. Cleanup is not correctness-critical
    // for the test about to run (each test uses its own uniquely-timestamped
    // keys), so a blip here must never turn into a hard test failure.
    try {
      await Promise.race([
        scanDel(sharedRedis, `${NAMESPACE}:test-*`),
        new Promise((_, reject) =>
          setTimeout(() => reject(new Error('scanDel timed out')), 5000),
        ),
      ]);
    } catch (error) {
      console.warn('   beforeEach cleanup skipped:', error);
    }
  }
}, 10000);

/**
 * Delete all keys matching a pattern using SCAN so we never block Redis
 * with a single O(N) KEYS call.
 */
async function scanDel(
  redis: import('ioredis').Redis,
  pattern: string,
): Promise<number> {
  let cursor = '0';
  let deleted = 0;
  do {
    const [next, keys] = await redis.scan(
      cursor,
      'MATCH',
      pattern,
      'COUNT',
      100,
    );
    cursor = next;
    if (keys.length > 0) {
      deleted += await redis.del(...keys);
    }
  } while (cursor !== '0');
  return deleted;
}

export async function flushTestKeys(
  redis: import('ioredis').Redis,
  prefix: string = 'test-*',
): Promise<number> {
  return scanDel(redis, `${NAMESPACE}:${prefix}`);
}

/**
 * Poll until `condition` returns true or the timeout expires.
 * Throws if the timeout is reached, making the calling test fail with a
 * meaningful message rather than a confusing assertion on stale state.
 */
export async function waitFor(
  condition: () => boolean | Promise<boolean>,
  timeoutMs: number = 3000,
  intervalMs: number = 50,
): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (await condition()) return;
    await new Promise((r) => setTimeout(r, intervalMs));
  }
  throw new Error(`Condition not met within ${timeoutMs}ms`);
}

export function createTestNamespace(): string {
  return `test-${Date.now()}-${Math.random().toString(36).substring(2, 9)}`;
}

/**
 * Helper function to check if running in Kubernetes environment
 */
export function isKubernetesAvailable(): boolean {
  try {
    execSync('kubectl cluster-info', { stdio: 'pipe', timeout: 10000 });
    return true;
  } catch {
    return false;
  }
}

/**
 * Helper function to check if kubeclaw is fully deployed (helm install complete).
 * Checks for the Redis service rather than just the namespace, since the namespace
 * is pre-created before helm runs and would give a false positive.
 */
export function isKubeclawDeployed(): boolean {
  const result = spawnSync(
    'kubectl',
    ['get', 'service', 'kubeclaw-redis', '-n', 'kubeclaw'],
    { stdio: 'pipe', timeout: 5000 },
  );
  return result.status === 0;
}

/**
 * Helper function to check if Redis is available
 */
export async function isRedisAvailable(): Promise<boolean> {
  const { default: Redis } = await import('ioredis');
  const redis = new Redis(getRedisUrl(), {
    connectTimeout: 5000,
    maxRetriesPerRequest: 1,
  });

  try {
    await redis.ping();
    await redis.quit();
    return true;
  } catch {
    return false;
  }
}

/**
 * Helper that throws an error if Kubernetes is not available
 * This causes tests to fail rather than skip, ensuring infrastructure requirements are met
 */
export function requireKubernetes(): void {
  if (!isKubernetesAvailable()) {
    throw new Error(
      'Kubernetes is required for this test but is not available.\n\n' +
        'To fix this issue:\n' +
        '1. Ensure minikube is installed: https://minikube.sigs.k8s.io/docs/start/\n' +
        '2. Start minikube: minikube start --driver=docker --memory=4096 --cpus=2\n' +
        '3. Or run: make setup-minikube\n\n' +
        'The global setup should have attempted to start minikube automatically. ' +
        'If it failed, please start minikube manually and try again.',
    );
  }
}

/**
 * Helper to skip test if Kubernetes is not available (legacy - prefer requireKubernetes)
 * This is kept for backward compatibility with tests that specifically check error handling
 */
export function skipIfNoKubernetes() {
  if (!isKubernetesAvailable()) {
    return test.skip;
  }
  return test;
}

/**
 * Helper to skip test if Redis is not available
 */
export async function skipIfNoRedis() {
  if (!(await isRedisAvailable())) {
    return test.skip;
  }
  return test;
}

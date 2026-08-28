/**
 * Tool Job Spawn Watcher E2E Tests
 *
 * Verifies that the orchestrator's startToolJobSpawnWatcher() correctly:
 *   - Reads from kubeclaw:spawn-agent-job stream
 *   - Runs the tool job via jobRunner.runToolJob()
 *   - Writes result to kubeclaw:agent-job-result:{agentJobId} with
 *     `result` and `status` fields
 *
 * The tool job will fail quickly (bad API key) — that's intentional;
 * we only verify the result stream gets written.
 *
 * Runs its own orchestrator + Redis via Helm into an isolated namespace
 * (kubeclaw-e2e-tooljobresult) so it never depends on — or interferes
 * with — the shared `kubeclaw` namespace's orchestrator/Redis.
 *
 * Run:
 *   npx vitest run --config vitest.e2e.config.ts e2e/tool-job-result.test.ts
 */
import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { spawnSync } from 'child_process';
import { isKubernetesAvailable } from './setup.js';
import { startPortForward, type PortForwardHandle } from './lib/port-forward.js';

// ── Constants ─────────────────────────────────────────────────────────────────

const NAMESPACE =
  process.env.TOOL_JOB_RESULT_E2E_NAMESPACE || 'kubeclaw-e2e-tooljobresult';
const RELEASE = 'ke2e-tooljobresult';
const CHART_DIR = './helm/kubeclaw';
/** Unique local port — does not clash with any other e2e port-forward. */
const REDIS_LOCAL_PORT = 16383;
const REDIS_PASSWORD = 'e2e-tooljobresult-redis-pass';
const RESULT_STREAM_TTL_MS = 120_000; // orchestrator keeps streams for 2 min

const clusterAvailable = isKubernetesAvailable();

let portForward: PortForwardHandle | null = null;
let redis: import('ioredis').default | null = null;

// ── Helpers ───────────────────────────────────────────────────────────────────

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

function pollStream(
  client: import('ioredis').default,
  stream: string,
  timeoutMs: number,
): Promise<Record<string, string>> {
  const deadline = Date.now() + timeoutMs;
  return new Promise((resolve, reject) => {
    const check = async () => {
      try {
        // Read all entries from the beginning
        const results = await client.xrange(stream, '-', '+');
        if (results.length > 0) {
          const [, fields] = results[0];
          const obj: Record<string, string> = {};
          for (let i = 0; i < fields.length; i += 2) obj[fields[i]] = fields[i + 1];
          return resolve(obj);
        }
      } catch {
        // stream may not exist yet
      }
      if (Date.now() >= deadline) {
        return reject(new Error(`Timed out waiting for entries on ${stream}`));
      }
      setTimeout(check, 3000);
    };
    check();
  });
}

function waitForDeploymentReady(
  deployment: string,
  timeoutMs: number,
): void {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const r = spawnSync(
      'kubectl',
      [
        '-n', NAMESPACE, 'get', 'deployment', deployment,
        '-o', 'jsonpath={.status.readyReplicas}',
      ],
      { encoding: 'utf8', stdio: 'pipe', timeout: 15_000 },
    );
    if (r.status === 0 && r.stdout.trim() === '1') return;
    spawnSync('sleep', ['3']);
  }
  throw new Error(`Deployment ${deployment} not ready after ${timeoutMs}ms`);
}

function helmInstall(): void {
  spawnSync(
    'kubectl',
    ['delete', 'namespace', NAMESPACE, '--ignore-not-found', '--timeout=60s'],
    { stdio: 'pipe', timeout: 90_000 },
  );
  spawnSync(
    'kubectl',
    ['wait', '--for=delete', `ns/${NAMESPACE}`, '--timeout=90s'],
    { stdio: 'pipe', timeout: 100_000 },
  );

  const result = spawnSync(
    'helm',
    [
      'upgrade', '--install',
      RELEASE, CHART_DIR,
      '--namespace', NAMESPACE,
      '--create-namespace',
      '--timeout', '180s',
      '--set', `namespace=${NAMESPACE}`,
      '--set', 'secrets.anthropicApiKey=test-key',
      '--set', 'image.tag=e2e-test',
      '--set', 'image.pullPolicy=IfNotPresent',
      '--set', 'orchestrator.replicas=1',
      '--set', 'orchestrator.admin.enabled=false',
      '--set', 'credentialInjection.mode=off',
      '--set', `redis.password=${REDIS_PASSWORD}`,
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

describe.skipIf(!clusterAvailable)('Tool Job Spawn Watcher', () => {
  beforeAll(async () => {
    if (!clusterAvailable) return;

    const skipInstall = process.env.KUBECLAW_SKIP_HELM_INSTALL === 'true';
    if (!skipInstall) {
      helmInstall();
    }

    waitForDeploymentReady('kubeclaw-orchestrator', 240_000);
    spawnSync(
      'kubectl',
      ['-n', NAMESPACE, 'rollout', 'status', 'statefulset/kubeclaw-redis', '--timeout=180s'],
      { stdio: 'pipe', timeout: 190_000 },
    );

    portForward = await startPortForward({
      namespace: NAMESPACE,
      target: 'svc/kubeclaw-redis',
      localPort: REDIS_LOCAL_PORT,
      remotePort: 6379,
      reconnect: true,
      probeTimeoutMs: 30_000,
    });

    const { default: Redis } = await import('ioredis');
    redis = new Redis(
      `redis://orchestrator:${REDIS_PASSWORD}@localhost:${REDIS_LOCAL_PORT}`,
      { connectTimeout: 10_000, maxRetriesPerRequest: 3, lazyConnect: true },
    );
    await redis.connect();
    await redis.ping();
  }, 360_000);

  afterAll(async () => {
    if (!clusterAvailable) return;

    if (redis) {
      await redis.quit().catch(() => {});
      redis = null;
    }
    if (portForward) {
      portForward.stop();
      portForward = null;
    }

    spawnSync('helm', ['uninstall', RELEASE, '--namespace', NAMESPACE], {
      encoding: 'utf8',
      stdio: 'pipe',
      timeout: 60_000,
    });
    spawnSync(
      'kubectl',
      ['delete', 'namespace', NAMESPACE, '--ignore-not-found', '--timeout=60s'],
      { encoding: 'utf8', stdio: 'pipe', timeout: 90_000 },
    );
  }, 120_000);

  it('result is written to kubeclaw:agent-job-result:{agentJobId} after job completes', async (ctx) => {
    if (!clusterAvailable || !redis) ctx.skip();
    const client = redis!;

    const agentJobId = `e2e-ajr-${Date.now()}`;
    const groupFolder = `ajr-test-${Date.now()}`;
    const resultStream = `kubeclaw:agent-job-result:${agentJobId}`;

    // Wait one BLOCK cycle so the watcher's lastId='$' is past our publish
    await sleep(6000);

    await client.xadd(
      'kubeclaw:spawn-agent-job', '*',
      'agentJobId', agentJobId,
      'groupFolder', groupFolder,
      'chatJid', 'e2e-test@e2e',
      'prompt', 'Reply with the single word: DONE',
      'channel', '',
    );

    console.log(`⏳ Waiting for result on ${resultStream}...`);

    // The tool job runs in K8s and will fail (bad API key), but the
    // orchestrator must still write the result/error to the result stream.
    // activeDeadlineSeconds for the job is ~70s (IDLE_TIMEOUT+30s when
    // CONTAINER_TIMEOUT is overridden to 30s in the helm install).
    // We allow up to 120s for the whole cycle.
    const fields = await pollStream(client, resultStream, RESULT_STREAM_TTL_MS);

    expect(fields).toHaveProperty('result');
    expect(fields).toHaveProperty('status');

    // status should be one of the known terminal values
    expect(['success', 'completed', 'error', 'timeout', 'failed']).toContain(fields.status);

    console.log(`✅ Tool job result received: status=${fields.status}`);
  }, 150_000);
});

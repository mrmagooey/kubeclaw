/**
 * Tool Pod Spawn Watcher E2E Tests
 *
 * Verifies that the orchestrator's startToolPodSpawnWatcher() correctly processes
 * messages from the kubeclaw:spawn-tool-pod stream and creates the right K8s jobs:
 *
 *   - Sidecar (toolImage present) → two-container job (app=kubeclaw-sidecar-tool)
 *     with kubeclaw-tool-bridge + user-tool containers
 *   - Sidecar with requestMapping → bridge container carries KUBECLAW_TOOL_REQUEST_MAPPING
 *     (direct jobRunner call — the branch's createSidecarToolPodJob stamps the env)
 *
 * Requires: orchestrator running in cluster (same prerequisite as orchestrator.test.ts).
 * The global-setup ensures minikube + helm chart are up before tests run.
 */
import { describe, it, expect, beforeAll } from 'vitest';
import { spawnSync } from 'child_process';
import { requireKubernetes, getSharedRedis, getNamespace } from './setup.js';

const NAMESPACE = getNamespace();

interface K8sJob {
  metadata: {
    name: string;
    creationTimestamp: string;
    labels?: Record<string, string>;
  };
  spec: {
    template: {
      spec: {
        containers: Array<{ name: string; image: string; env?: Array<{ name: string; value?: string }> }>;
        volumes?: Array<{ name: string; emptyDir?: object }>;
      };
    };
  };
}

function pollForJob(labelSelector: string, timeoutMs = 60000): Promise<K8sJob> {
  const deadline = Date.now() + timeoutMs;
  return new Promise((resolve, reject) => {
    const check = () => {
      const result = spawnSync(
        'kubectl',
        ['get', 'jobs', '-n', NAMESPACE, '-l', labelSelector, '-o', 'json'],
        { encoding: 'utf8', stdio: ['pipe', 'pipe', 'pipe'] },
      );
      if (result.status === 0) {
        const items = (JSON.parse(result.stdout) as { items: K8sJob[] }).items;
        if (items.length > 0) return resolve(items[0]);
      }
      if (Date.now() >= deadline) {
        return reject(new Error(`Timed out waiting for job with label ${labelSelector}`));
      }
      setTimeout(check, 3000);
    };
    check();
  });
}

describe('Tool Pod Spawn Watcher', () => {
  let orchestratorRunning = false;

  beforeAll(() => {
    requireKubernetes();
    try {
      const result = spawnSync(
        'kubectl',
        ['get', 'pods', '-n', NAMESPACE, '-l', 'app=kubeclaw-orchestrator', '-o', 'json'],
        { encoding: 'utf8', stdio: ['pipe', 'pipe', 'pipe'] },
      );
      if (result.status === 0) {
        const pods = JSON.parse(result.stdout).items as Array<{
          status: { phase: string; containerStatuses?: Array<{ ready: boolean }> };
        }>;
        if (pods.length > 0 && pods[0].status.phase === 'Running') {
          orchestratorRunning = pods[0].status.containerStatuses?.every((c) => c.ready) ?? false;
        }
      }
    } catch {
      // orchestrator not deployed
    }
  });

  // "sidecar spawn with toolImage creates a two-container job" (http-bridge
  // pattern) previously lived here. It relied on client-specified toolImage
  // dynamic spawning, removed in 9878863 for the channel-ACL security
  // hardening (orchestrator now only spawns tools it resolves by name from
  // the vetted catalog — see the "Unknown catalog tool; dropped spawn" guard
  // in src/k8s/ipc-redis.ts). No catalog tool currently uses pattern: http,
  // so this path is unreachable through the real spawn watcher; adding one
  // is a product decision (what tool should demonstrate it), not a test
  // fix. The two-container http-bridge job structure itself is still
  // covered directly at the unit level: src/k8s/job-runner.test.ts
  // > createSidecarToolPodJob > 'creates a two-container job for http
  // pattern' / 'sets KUBECLAW_TOOL_MODE=http-bridge env on bridge
  // container', which call createSidecarToolPodJob directly and don't
  // depend on catalog resolution.

  it('sidecar spawn with file pattern includes shared emptyDir volume', async (ctx) => {
    if (!orchestratorRunning) ctx.skip();
    const redis = getSharedRedis();
    if (!redis) ctx.skip();

    await redis.del('kubeclaw:spawn-tool-pod');
    await new Promise((r) => setTimeout(r, 6000));

    const agentJobId = `e2e-tpspawn-file-${Date.now()}`;
    const groupFolder = `spawn-file-${Date.now()}`;

    // 'bash' is a registered catalog tool with pattern: file — spawns
    // through the same createSidecarToolPodJob bridge path as an ad-hoc
    // toolImage would have, without needing arbitrary client-specified
    // images (removed in 9878863 for the channel-ACL security hardening).
    await redis.xadd(
      'kubeclaw:spawn-tool-pod', '*',
      'agentJobId', agentJobId,
      'groupFolder', groupFolder,
      'category', 'bash',
      'timeout', '60000',
      'channel', '',
    );

    const job = await pollForJob(
      `app=kubeclaw-sidecar-tool,kubeclaw/agent-job=${agentJobId}`,
    );

    const volumes = job.spec.template.spec.volumes ?? [];
    const sharedVol = volumes.find((v) => v.name === 'shared');
    expect(sharedVol).toBeDefined();
    expect(sharedVol!.emptyDir).toBeDefined();

    const bridge = job.spec.template.spec.containers.find(
      (c) => c.name === 'kubeclaw-tool-bridge',
    )!;
    const bridgeEnv = Object.fromEntries(
      (bridge.env ?? []).map((e) => [e.name, e.value ?? '']),
    );
    expect(bridgeEnv.KUBECLAW_TOOL_MODE).toBe('file-bridge');

    console.log(`✅ File-bridge sidecar job created with shared volume: ${job.metadata.name}`);
  }, 90000);

  it('sidecar spawn with requestMapping stamps KUBECLAW_TOOL_REQUEST_MAPPING on bridge container', async (ctx) => {
    // This test exercises the createSidecarToolPodJob path directly (not via the
    // deployed orchestrator's spawn watcher) because KUBECLAW_TOOL_REQUEST_MAPPING
    // is a new env var introduced in feat/http-request-mapping and the cluster's
    // current orchestrator predates it. Calling jobRunner directly creates a real
    // K8s Job in the same namespace and lets us read the bridge container's env
    // from the cluster to confirm the mapping is stamped correctly.
    if (!orchestratorRunning) ctx.skip();

    const { jobRunner } = await import('../src/k8s/job-runner.js');

    const requestMapping = {
      method: 'GET' as const,
      path: '/weather/{city}',
      responsePath: 'temp',
    };

    const agentJobId = `e2e-tpspawn-rm-${Date.now()}`;
    const groupFolder = `spawn-rm-${Date.now()}`;
    const toolName = 'weather-lookup';

    await jobRunner.createSidecarToolPodJob({
      agentJobId,
      groupFolder,
      toolName,
      toolSpec: {
        name: toolName,
        description: 'Weather lookup tool with HTTP request mapping',
        parameters: { type: 'object', properties: {} },
        image: 'alpine:latest',
        pattern: 'http',
        port: 8080,
        requestMapping,
      },
      timeout: 60000,
    });

    const job = await pollForJob(
      `app=kubeclaw-sidecar-tool,kubeclaw/agent-job=${agentJobId}`,
    );

    const containers = job.spec.template.spec.containers;
    expect(containers).toHaveLength(2);

    const bridge = containers.find((c) => c.name === 'kubeclaw-tool-bridge')!;
    expect(bridge).toBeDefined();

    const bridgeEnv = Object.fromEntries(
      (bridge.env ?? []).map((e) => [e.name, e.value ?? '']),
    );
    expect(bridgeEnv.KUBECLAW_TOOL_MODE).toBe('http-bridge');
    expect(bridgeEnv.KUBECLAW_TOOL_JOB_ID).toBe(agentJobId);
    expect(bridgeEnv.KUBECLAW_TOOL_REQUEST_MAPPING).toBeDefined();
    expect(JSON.parse(bridgeEnv.KUBECLAW_TOOL_REQUEST_MAPPING)).toEqual(requestMapping);

    console.log(`✅ Request-mapping sidecar job created: ${job.metadata.name}`);
  }, 90000);
});

/**
 * Minikube-live: install a channel from an image (Task 10, repo-split).
 *
 * Named minikube-live-*.test.ts (not the plan's literal
 * channel-install-from-image.test.ts) so vitest.minikube-live.config.ts's
 * `include: ['e2e/minikube-live*.test.ts']` picks it up and
 * vitest.e2e.config.ts's exclusion of the same glob keeps the regular e2e
 * config from also collecting it — see e2e/config.test.ts, which asserts
 * that exclusion exists. This file needs the minikube-live global setup
 * (admin port-forward, KUBECLAW_LIVE_ADMIN_PASS, CHANNEL_IMAGE_ALLOWLIST via
 * e2e/minikube-live-setup.ts), so it must run under that config only.
 *
 * Exercises the two admin tools Task 7 added on top of image-based channels:
 *   - register_channel_manifest({channel_type, image, http_port}) — persists
 *     an admin override and reconciles the kubeclaw-channel-manifests
 *     ConfigMap; validates the image against CHANNEL_IMAGE_ALLOWLIST.
 *   - install_channel({instance_name, channel_type, credentials}) — deploys
 *     the registered type as a named instance straight from its image (no
 *     init container, no runtime PVC — see src/k8s/channel-deploy.ts).
 *
 * global-setup installs the chart with orchestrator.channelImageAllowlist=
 * kubeclaw-* (e2e/minikube-live-setup.ts), so the second test's rejection
 * assertion is meaningful.
 */
import { describe, it, expect, afterAll } from 'vitest';
import { spawnSync } from 'node:child_process';
import { runAdminToolHttp } from './lib/admin-tool-http.js';
import { HTTP_IMAGE } from './minikube-live-setup.js';

const NAMESPACE = 'kubeclaw-live';
const CHANNEL_TYPE = 'httpfix';
const INSTANCE = 'httpfix-a';
const BASE = `kubeclaw-channel-${INSTANCE}`;
// Real kubeclaw-channel-http image (sub-plan D) — this test actually deploys
// and waits for rollout, so the image must exist and be pullable in
// minikube's Docker daemon (ensured by global setup's ensureExternalChannelImage).
const FIXTURE_IMAGE = HTTP_IMAGE;

// Every resource deployChannel() (src/k8s/channel-deploy.ts) creates for a
// plain (no-sidecar) http-type instance.
const RESOURCES: Array<[kind: string, name: string]> = [
  ['deployment', BASE],
  ['service', BASE],
  ['networkpolicy', `${BASE}-ingress`],
  ['secret', `${BASE}-credentials`],
  ['pvc', `${BASE}-groups`],
  ['pvc', `${BASE}-store`],
  ['pvc', `${BASE}-sessions`],
];

function kubectl(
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

function cleanupInstanceResources(): void {
  for (const [kind, name] of RESOURCES) {
    kubectl([
      'delete',
      kind,
      name,
      '-n',
      NAMESPACE,
      '--ignore-not-found',
      '--wait=false',
    ]);
  }
}

/**
 * executeTool (src/admin-shell.ts) always returns HTTP 200 for a recognised
 * tool name, with the tool's own result as the body: JSON on success, an
 * "Error: ..." string on failure. runAdminToolHttp's `ok` only reflects the
 * HTTP layer, so callers must inspect the body to know whether the tool
 * itself succeeded. Mirrors callTool() in
 * e2e/minikube-live-channel-manifest-registry.test.ts.
 */
function callTool(toolName: string, input: Record<string, unknown>): unknown {
  const res = runAdminToolHttp(toolName, input, { timeout: 60_000 });
  if (!res.ok) {
    throw new Error(`${toolName} via /tools failed: ${res.stderr}`);
  }
  const text = res.stdout.trim();
  try {
    return JSON.parse(text);
  } catch {
    return text;
  }
}

afterAll(() => {
  cleanupInstanceResources();
});

describe('Minikube-live: install a channel from an image', () => {
  it(
    'registers a manifest with an image and installs an instance from it',
    async () => {
      // Pre-clean any leftovers from a previous failed/aborted run.
      cleanupInstanceResources();

      const reg = callTool('register_channel_manifest', {
        channel_type: CHANNEL_TYPE,
        image: FIXTURE_IMAGE,
        http_port: 4080,
      });
      expect(reg).toHaveProperty('channel_type', CHANNEL_TYPE);
      expect(reg).toHaveProperty('source', 'admin-registered');

      const inst = callTool('install_channel', {
        instance_name: INSTANCE,
        channel_type: CHANNEL_TYPE,
        credentials: { HTTP_CHANNEL_USERS: 'e2e:e2e' },
      });
      expect(inst).toHaveProperty('ok', true);
      expect(inst).toHaveProperty('deployment', BASE);

      const image = kubectl([
        'get',
        'deploy',
        BASE,
        '-n',
        NAMESPACE,
        '-o',
        'jsonpath={.spec.template.spec.containers[0].image}',
      ]);
      expect(image.ok).toBe(true);
      expect(image.stdout.trim()).toBe(FIXTURE_IMAGE);

      // The channel pod runs the manifest image directly — no init container
      // stages a runtime (src/k8s/channel-deploy.ts: "no init container, no
      // runtime PVC — every channel pod is a host now").
      const inits = kubectl([
        'get',
        'deploy',
        BASE,
        '-n',
        NAMESPACE,
        '-o',
        'jsonpath={.spec.template.spec.initContainers[*].name}',
      ]);
      expect(inits.ok).toBe(true);
      expect(inits.stdout).not.toContain('stage-runtime');

      const rollout = kubectl(
        ['rollout', 'status', `deploy/${BASE}`, '-n', NAMESPACE, '--timeout=180s'],
        { timeout: 190_000 },
      );
      expect(rollout.ok, `rollout status failed:\n${rollout.stdout}\n${rollout.stderr}`).toBe(
        true,
      );
    },
    300_000,
  );

  it(
    'rejects an image outside CHANNEL_IMAGE_ALLOWLIST',
    async () => {
      // global setup installs the chart with orchestrator.channelImageAllowlist
      // =kubeclaw-* (e2e/minikube-live-setup.ts), so this image is rejected.
      const res = runAdminToolHttp(
        'register_channel_manifest',
        { channel_type: 'evil', image: 'docker.io/evil/x:1' },
        { timeout: 30_000 },
      );
      // The route itself succeeds (200) — the rejection is executeTool's
      // "Error: ..." string body, not an HTTP-level failure.
      expect(res.ok).toBe(true);
      expect(res.stdout).toMatch(/CHANNEL_IMAGE_ALLOWLIST/);
    },
    60_000,
  );
});

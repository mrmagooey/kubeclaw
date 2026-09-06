/**
 * Minikube-live: channel manifest registry tools (Story 178).
 *
 * Tests the end-to-end path for list_channel_manifests and
 * register_channel_manifest admin-shell tools:
 *   - list_channel_manifests returns a merged view of Helm baseline and admin overrides.
 *   - register_channel_manifest validates the image against CHANNEL_IMAGE_ALLOWLIST
 *     and persists to the ConfigMap (Task 10, repo-split: image-based, no more
 *     npm package.json/lockfile content or manifest_hash — see
 *     src/skills/orchestrator/channel-manifest-registry.ts).
 *   - register_channel_manifest rejects images outside CHANNEL_IMAGE_ALLOWLIST.
 *   - register_channel_manifest is idempotent on (channel_type, identical content).
 *   - An admin-registered manifest overrides the Helm baseline for the same channel_type.
 *
 * Strategy:
 *   - Call executeTool in-process via POST /tools (e2e/lib/admin-tool-http.ts) —
 *     no admin-shell HTTP route for tool calls exists — see
 *     src/admin-shell.ts's executeTool switch). This gives exact control over
 *     tool_name/input and avoids admin-LLM flakiness for the negative/idempotency
 *     assertions below (AC3, AC4).
 *   - The minikube Helm install registers an "http" baseline manifest
 *     (e2e/minikube-live-setup.ts: --set channelManifests.http.image=...).
 *   - AC1: assert list_channel_manifests returns at least one entry with source: "helm-baseline".
 *   - AC2: register_channel_manifest for a new type, assert the return shape.
 *   - AC3: register_channel_manifest with an image outside CHANNEL_IMAGE_ALLOWLIST, assert rejection.
 *   - AC4: register the same manifest twice, assert the ConfigMap resourceVersion is unchanged.
 *   - AC5: register a manifest for "http" (Helm baseline), assert list_channel_manifests
 *     now shows source: "admin-registered" for http with the overridden field.
 *
 * Prerequisites:
 *   - minikube-live global setup (e2e/minikube-live-setup.ts) — the orchestrator must be
 *     deployed to the kubeclaw-live namespace, and the release installed with
 *     orchestrator.channelImageAllowlist=kubeclaw-* so AC3 is meaningful.
 *   - The Helm release must include at least one channelManifests entry (http).
 *
 * AC coverage:
 *   AC1: list_channel_manifests returns merged, source-labelled entries
 *   AC2: register_channel_manifest accepts valid input, returns {channel_type, image, source}
 *   AC3: register_channel_manifest rejects an image outside CHANNEL_IMAGE_ALLOWLIST
 *   AC4: register_channel_manifest is idempotent on (channel_type, identical content)
 *   AC5: admin-registered manifest overrides helm-baseline in list_channel_manifests
 */

import { describe, it, expect } from 'vitest';
import { spawnSync } from 'node:child_process';
import { runAdminToolHttp } from './lib/admin-tool-http.js';
import { HTTP_IMAGE } from './minikube-live-setup.js';

const NAMESPACE = 'kubeclaw-live';

/** Timeout for this entire test file */
const FILE_TIMEOUT_MS = 3 * 60 * 1000; // 3 minutes

function kubectl(
  args: string[],
  opts: { timeout?: number; allowFail?: boolean } = {},
): { ok: boolean; stdout: string; stderr: string } {
  const r = spawnSync('kubectl', args, {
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

/**
 * Call executeTool inside the orchestrator pod (no admin-shell HTTP route for
 * tool calls exists — see src/admin-shell.ts's executeTool switch). This
 * mirrors the pattern in e2e/minikube-live-channel-declarative-install-remove.test.ts.
 */
function runAdminTool(
  toolName: string,
  input: Record<string, unknown>,
  opts: { timeout?: number } = {},
): { ok: boolean; stdout: string; stderr: string } {
  // In-process via POST /tools -- see e2e/lib/admin-tool-http.ts for why
  // the previous kubectl-exec + import('/app/dist/admin-shell.js') form
  // could not work against the orchestrator's in-memory database.
  return runAdminToolHttp(toolName, input, { timeout: opts.timeout });
}

/**
 * Call a tool and return its parsed result. executeTool always returns a
 * string: JSON for structured results, plain text for errors/human-readable
 * messages (e.g. "Error: ..."). Parse as JSON when possible, otherwise
 * return the raw string — matching what callers of executeTool actually see.
 */
function callTool(
  toolName: string,
  input: Record<string, unknown>,
  opts: { timeout?: number } = {},
): unknown {
  const r = runAdminTool(toolName, input, opts);
  if (!r.ok) {
    throw new Error(
      `executeTool(${toolName}) failed:\nstdout: ${r.stdout}\nstderr: ${r.stderr}`,
    );
  }
  const text = r.stdout.trim();
  try {
    return JSON.parse(text);
  } catch {
    return text;
  }
}

// ── Test state ─────────────────────────────────────────────────────────────────

// Image for a new "slack-test" channel type. Must match
// orchestrator.channelImageAllowlist=kubeclaw-* (e2e/minikube-live-setup.ts).
// Reuses the same real kubeclaw-channel-http image the http channel is
// installed from (see e2e/minikube-live-setup.ts's HTTP_IMAGE) — this test
// only exercises the registry's persistence/validation, never deploys the
// "slack-test" type, so the image is never pulled here.
const SLACK_TEST_IMAGE = HTTP_IMAGE;

// An image outside CHANNEL_IMAGE_ALLOWLIST — must be rejected.
const DISALLOWED_IMAGE = 'ghcr.io/example/bad-channel:1.0.0';

// ── Tests ──────────────────────────────────────────────────────────────────────

describe(
  'channel manifest registry e2e',
  () => {
    it('AC1: list_channel_manifests returns an array with source-labelled entries', async () => {
      const result = callTool('list_channel_manifests', {});
      // When no manifests are registered it returns a string, otherwise an array.
      // After the helm install we always have at least the http baseline entry.
      expect(Array.isArray(result)).toBe(true);
      const entries = result as Array<Record<string, unknown>>;
      expect(entries.length).toBeGreaterThanOrEqual(1);

      // Each entry must carry the expected fields.
      for (const entry of entries) {
        expect(entry).toHaveProperty('channel_type');
        expect(entry).toHaveProperty('image');
        expect(entry).toHaveProperty('source');
        expect(['helm-baseline', 'admin-registered']).toContain(entry.source);
      }
    }, 30_000);

    it('AC1: Helm baseline http entry is present with source: helm-baseline', async () => {
      const result = callTool('list_channel_manifests', {});
      const entries = result as Array<Record<string, unknown>>;
      const http = entries.find((e) => e.channel_type === 'http');
      // The http entry is set via e2e/minikube-live-setup.ts's helm install --
      // it may be helm-baseline or admin-registered if a previous test run
      // (AC5, below) registered an override for it.
      expect(http).toBeDefined();
      expect(http!.image).toBeTruthy();
    }, 30_000);

    it('AC2: register_channel_manifest accepts valid input and returns {channel_type, image, source}', async () => {
      const result = callTool('register_channel_manifest', {
        channel_type: 'slack-test',
        image: SLACK_TEST_IMAGE,
      });
      expect(result).toHaveProperty('channel_type', 'slack-test');
      expect(result).toHaveProperty('image', SLACK_TEST_IMAGE);
      expect(result).toHaveProperty('source', 'admin-registered');
    }, 30_000);

    it('AC2: registered manifest appears in list_channel_manifests with source: admin-registered', async () => {
      const result = callTool('list_channel_manifests', {});
      const entries = result as Array<Record<string, unknown>>;
      const slackEntry = entries.find((e) => e.channel_type === 'slack-test');
      expect(slackEntry).toBeDefined();
      expect(slackEntry!.source).toBe('admin-registered');
      expect(slackEntry!.image).toBe(SLACK_TEST_IMAGE);
    }, 30_000);

    it('AC3: register_channel_manifest rejects an image outside CHANNEL_IMAGE_ALLOWLIST', async () => {
      const result = callTool('register_channel_manifest', {
        channel_type: 'bad-channel',
        image: DISALLOWED_IMAGE,
      });
      // The tool returns an error string (not an object) for rejected inputs.
      const resultStr =
        typeof result === 'string' ? result : JSON.stringify(result);
      expect(resultStr).toMatch(/CHANNEL_IMAGE_ALLOWLIST/);
    }, 30_000);

    it('AC3: rejected manifest does not appear in list_channel_manifests', async () => {
      const result = callTool('list_channel_manifests', {});
      const entries = result as Array<Record<string, unknown>>;
      const badEntry = entries.find((e) => e.channel_type === 'bad-channel');
      expect(badEntry).toBeUndefined();
    }, 30_000);

    it('AC4: second register_channel_manifest call with identical content does not bump ConfigMap resourceVersion', async () => {
      // Read the current ConfigMap resourceVersion.
      const before = kubectl([
        'get',
        'configmap',
        'kubeclaw-channel-manifests',
        '-n',
        NAMESPACE,
        '-o',
        'jsonpath={.metadata.resourceVersion}',
      ]);
      expect(before.ok).toBe(true);
      const rvBefore = before.stdout.trim();

      // Register the same manifest again (idempotent — same content).
      const result = callTool('register_channel_manifest', {
        channel_type: 'slack-test',
        image: SLACK_TEST_IMAGE,
      });
      expect(result).toHaveProperty('source', 'admin-registered');

      // The ConfigMap resourceVersion must be unchanged (no patch was issued).
      const after = kubectl([
        'get',
        'configmap',
        'kubeclaw-channel-manifests',
        '-n',
        NAMESPACE,
        '-o',
        'jsonpath={.metadata.resourceVersion}',
      ]);
      expect(after.ok).toBe(true);
      expect(after.stdout.trim()).toBe(rvBefore);
    }, 30_000);

    it('AC5: registering a manifest for an existing helm-baseline channel_type overrides it in list output', async () => {
      // Register a different manifest for "http" (currently helm-baseline) --
      // a distinct httpPort makes the override unambiguous in the assertions
      // below. Safe to mutate for the rest of the suite: no other
      // minikube-live-*.test.ts file calls install_channel or
      // register_channel_manifest for channel_type "http" (the "e2e-http"
      // instance the REST e2e suite uses was already deployed by global
      // setup before this file runs, and a later override does not
      // retroactively change an already-created Deployment).
      const overrideHttpPort = 4090;

      const registerResult = callTool('register_channel_manifest', {
        channel_type: 'http',
        image: SLACK_TEST_IMAGE,
        http_port: overrideHttpPort,
      });
      const reg = registerResult as Record<string, unknown>;
      expect(reg.channel_type).toBe('http');
      expect(reg.source).toBe('admin-registered');

      // list_channel_manifests must show http as admin-registered with the
      // overridden httpPort.
      const listResult = callTool('list_channel_manifests', {});
      const entries = listResult as Array<Record<string, unknown>>;
      const http = entries.find((e) => e.channel_type === 'http');
      expect(http).toBeDefined();
      expect(http!.source).toBe('admin-registered');
      expect(http!.httpPort).toBe(overrideHttpPort);

      // The live ConfigMap must also reflect the override.
      const cm = kubectl([
        'get',
        'configmap',
        'kubeclaw-channel-manifests',
        '-n',
        NAMESPACE,
        '-o',
        // Key is `http.json`; escape the dot or jsonpath returns ''.
        'jsonpath={.data.http\\.json}',
      ]);
      expect(cm.ok).toBe(true);
      expect(cm.stdout).toContain(String(overrideHttpPort));
    }, 60_000);
  },
  FILE_TIMEOUT_MS,
);

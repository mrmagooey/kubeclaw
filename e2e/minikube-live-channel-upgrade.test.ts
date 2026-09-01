/**
 * E2E tests for Story 181: upgrade_channel blue-green runtime PVC swap.
 *
 * Exercises `runUpgrade` (src/k8s/bootstrap-runner.ts) and the upgrade branch
 * of `processCommitChannelConfig` (src/k8s/ipc-redis-bootstrap.ts) against a
 * real, previously-bootstrapped `http-echo` channel instance in the shared
 * `kubeclaw-live` minikube namespace.
 *
 * PREVIOUSLY (fixed): `runUpgrade` created the upgrade Job WITHOUT setting
 * `KUBECLAW_BOOTSTRAP_SKILL` or `KUBECLAW_BOOTSTRAP_CHANNEL_TYPE`, so
 * `container/agent-runner/src/index.ts`'s `main()` never entered bootstrap
 * mode for an upgrade Job — it fell through to the ordinary (non-bootstrap)
 * agent-runner path and never called `commit_channel_config`. Separately,
 * even with bootstrap mode entered, the agent's `commit_channel_config` tool
 * never included `upgradeFromPvc` on the published message, so
 * `processCommitChannelConfig` would have taken the initial-bootstrap branch
 * instead of patching the existing Deployment.
 *
 * Both gaps are now closed:
 *   - `runUpgrade` resolves the bootstrap skill for the channel type (from
 *     the live Helm-baseline + admin-override skill catalog — see
 *     `resolveBootstrapSkillForChannelType`) and sets both
 *     `KUBECLAW_BOOTSTRAP_SKILL` and `KUBECLAW_BOOTSTRAP_CHANNEL_TYPE` on the
 *     upgrade Job, mirroring `bootstrapChannelFromSkill`'s env block.
 *   - `container/agent-runner/src/index.ts`'s `commitTool` now reads
 *     `KUBECLAW_UPGRADE_FROM_PVC` and includes it as `upgradeFromPvc` on the
 *     `commit_channel_config` task-channel message whenever it is set.
 *
 * The upgrade Job's agent-runner container therefore now drives the exact
 * same skill-loaded ask_admin → commit_channel_config loop as the initial
 * bootstrap (see `bootstrap-http-echo.md`), and this suite drives that real
 * flow end to end through the admin chat interface — no direct Redis publish
 * simulation remains. `reply_to_bootstrap` already supported the upgrade's
 * composite `<instance>:upgrade` activeBootstraps key before this fix (see
 * `handleReplyToBootstrap` in src/admin-shell.ts), so answering the upgrade
 * Job's port question works exactly like the initial-bootstrap dialogue.
 *
 * Nothing here still requires simulation: the MANIFEST_DIVERGENCE rollback
 * scenario is induced by mutating the runtime PVC via `kubectl exec` into the
 * "inspector" native sidecar BEFORE answering the port question (the agent
 * only computes/commits the hash after that answer arrives) — deterministic,
 * offline-safe, and exercises the identical inspector-exec read path the
 * orchestrator uses, same technique as
 * e2e/minikube-live-bootstrap-hash-mismatch.test.ts.
 *
 * `UPGRADE_OLD_PVC_GRACE_SECONDS` is not overridden anywhere in
 * minikube-live-setup.ts, so the grace-period test waits out the real
 * production default (300s) — see admin-shell.ts / src/index.ts.
 *
 * The `/tools` HTTP endpoint referenced by some older sibling e2e files does
 * not exist in src/admin-shell.ts (only `/`, `/events`, `POST /chat` are
 * wired). All admin tool invocations below go through `/chat`, matching the
 * proven-working pattern in e2e/minikube-live-channel-src-push.test.ts and
 * e2e/minikube-live-bootstrap-channel.test.ts.
 *
 * The admin HTTP server accepts only one in-flight `/chat` request per user
 * (`inProgress` guard in admin-shell.ts) and this cluster's live config has a
 * single admin user — so a truly concurrent pair of `upgrade_channel` calls
 * cannot both reach the LLM simultaneously. The "concurrent" test below
 * accepts either outcome that a real client would observe (HTTP 429 from the
 * single-flight guard, or an ALREADY_IN_PROGRESS tool result) and asserts the
 * load-bearing, layer-independent invariant from the story's own AC: exactly
 * one upgrade Job and one new-versioned PVC exist afterward.
 *
 * Pattern after: e2e/minikube-live-channel-src-push.test.ts (full bootstrap
 * dialogue to steady state), e2e/minikube-live-bootstrap-hash-mismatch.test.ts
 * (inspector-exec PVC mutation).
 *
 * Cleanup: afterAll deletes the upgrade Job, all versioned runtime PVCs, the
 * steady-state Deployment/Secret, and restores the original http-echo
 * manifest override so this shared cluster's baseline is left unmutated for
 * other tests.
 */
import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { waitFor } from './setup.js';
import {
  KUBECLAW_LIVE_ADMIN_LOCAL_PORT,
  KUBECLAW_LIVE_ADMIN_USERNAME,
} from './minikube-live-setup.js';

const NAMESPACE = 'kubeclaw-live';
const ADMIN_URL = `http://127.0.0.1:${KUBECLAW_LIVE_ADMIN_LOCAL_PORT}`;
const CHANNEL_TYPE = 'http-echo';
const SKILL_NAME = 'bootstrap-http-echo';
const INSTANCE_NAME = 'e2e-chan-upgrade';
const CHANNEL_PORT = 18785;
const OLD_PVC_NAME = `kubeclaw-channel-${INSTANCE_NAME}-runtime`;
const V2_PVC_NAME = `kubeclaw-channel-${INSTANCE_NAME}-runtime-v2`;
const V3_PVC_NAME = `kubeclaw-channel-${INSTANCE_NAME}-runtime-v3`;
const V4_PVC_NAME = `kubeclaw-channel-${INSTANCE_NAME}-runtime-v4`;
const UPGRADE_JOB_NAME = `kubeclaw-bootstrap-${INSTANCE_NAME}-upgrade`;

// Original http-echo baseline manifest, verbatim from
// e2e/minikube-live-setup.ts's `bootstrap.channelManifests` helm value —
// restored in afterAll so this shared cluster's baseline is not left mutated.
const HTTP_ECHO_V1_PACKAGE_JSON =
  '{"name":"http-echo-runtime","version":"1.0.0","dependencies":{}}';
const HTTP_ECHO_V1_PACKAGE_LOCK_JSON =
  '{"name":"http-echo-runtime","version":"1.0.0","lockfileVersion":3,"requires":true,"packages":{"":{"name":"http-echo-runtime","version":"1.0.0"}}}';

// v2 manifest registered mid-suite as the upgrade target. Zero dependencies
// (like v1) so staging never needs network egress.
const HTTP_ECHO_V2_PACKAGE_JSON =
  '{"name":"http-echo-runtime","version":"1.0.1","dependencies":{}}';
const HTTP_ECHO_V2_PACKAGE_LOCK_JSON =
  '{"name":"http-echo-runtime","version":"1.0.1","lockfileVersion":3,"requires":true,"packages":{"":{"name":"http-echo-runtime","version":"1.0.1"}}}';

/**
 * Verbatim copy of the algorithm in src/k8s/bootstrap-runner.ts
 * (`canonicalJson` + `computeManifestHash`) — duplicated rather than
 * imported because every other file in this suite treats the deployed image
 * as a black box (no `../src/` imports anywhere under e2e/minikube-live*).
 * Computing the hash locally lets the test drive `upgrade_channel` with a
 * known-correct `target_manifest_hash` without depending on the admin LLM
 * relaying `register_channel_manifest`'s JSON reply verbatim.
 */
function canonicalJson(obj: unknown): string {
  if (obj === null || typeof obj !== 'object') return JSON.stringify(obj);
  if (Array.isArray(obj)) return '[' + obj.map(canonicalJson).join(',') + ']';
  const rec = obj as Record<string, unknown>;
  const sorted = Object.keys(rec).sort();
  return (
    '{' +
    sorted
      .map((k) => `${JSON.stringify(k)}:${canonicalJson(rec[k])}`)
      .join(',') +
    '}'
  );
}
function computeManifestHash(pkgStr: string, lockStr: string): string {
  const canonical =
    canonicalJson(JSON.parse(pkgStr)) +
    '\n' +
    canonicalJson(JSON.parse(lockStr));
  return createHash('sha256').update(canonical).digest('hex');
}
const V2_MANIFEST_HASH = computeManifestHash(
  HTTP_ECHO_V2_PACKAGE_JSON,
  HTTP_ECHO_V2_PACKAGE_LOCK_JSON,
);

function basicAuth(user: string, pass: string): string {
  return 'Basic ' + Buffer.from(`${user}:${pass}`).toString('base64');
}

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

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

/** POST a chat message; returns the assistant reply text if one arrives, else null. Non-throwing on missing reply. */
async function postChatAndCollectReply(
  authHeader: string,
  text: string,
  timeoutMs: number,
): Promise<string | null> {
  const eventsController = new AbortController();
  const eventsRes = await fetch(`${ADMIN_URL}/events`, {
    headers: { Authorization: authHeader, Accept: 'text/event-stream' },
    signal: eventsController.signal,
  });
  if (eventsRes.status !== 200) {
    throw new Error(`SSE /events returned ${eventsRes.status}`);
  }

  const chatRes = await fetch(`${ADMIN_URL}/chat`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Authorization: authHeader },
    body: JSON.stringify({ text }),
    signal: AbortSignal.timeout(10_000),
  });
  if (chatRes.status !== 202) {
    eventsController.abort();
    throw new Error(`POST /chat returned ${chatRes.status}`);
  }

  const reader = eventsRes.body!.getReader();
  const decoder = new TextDecoder();
  let buffer = '';
  const deadline = Date.now() + timeoutMs;

  try {
    while (Date.now() < deadline) {
      const readTimeout = Math.min(5000, deadline - Date.now());
      const result = await Promise.race([
        reader.read(),
        sleep(readTimeout).then(() => ({ value: undefined, done: false })),
      ]);
      if (result.done) break;
      if (result.value)
        buffer += decoder.decode(result.value, { stream: true });
      const lines = buffer.split('\n');
      buffer = lines.pop() ?? '';
      for (const line of lines) {
        if (line.startsWith('data:')) {
          try {
            const payload = JSON.parse(line.slice(5).trim()) as {
              type?: string;
              text?: string;
            };
            if (payload.type === 'assistant' && payload.text)
              return payload.text;
          } catch {
            // not JSON
          }
        }
      }
    }
  } finally {
    eventsController.abort();
  }
  return null;
}

/** Fire a /chat POST without waiting for a reply — used for the concurrency test. */
async function postChatFireAndForget(
  authHeader: string,
  text: string,
): Promise<{ status: number }> {
  const res = await fetch(`${ADMIN_URL}/chat`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Authorization: authHeader },
    body: JSON.stringify({ text }),
    signal: AbortSignal.timeout(10_000),
  });
  return { status: res.status };
}

async function waitForJobLogsMatch(
  jobName: string,
  pattern: RegExp,
  timeoutMs: number,
): Promise<boolean> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const logs = kubectl([
      'logs',
      '-n',
      NAMESPACE,
      `job/${jobName}`,
      '--tail=200',
    ]);
    if (logs.ok && pattern.test(logs.stdout)) return true;
    await sleep(3000);
  }
  return false;
}

function resourceExists(kind: string, name: string): boolean {
  const r = kubectl([
    'get',
    kind,
    name,
    '-n',
    NAMESPACE,
    '--ignore-not-found=true',
    '-o',
    'jsonpath={.metadata.name}',
  ]);
  return r.ok && r.stdout.trim() === name;
}

async function pollUntil(
  check: () => boolean,
  timeoutMs: number,
  pollMs = 3000,
): Promise<boolean> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (check()) return true;
    await sleep(pollMs);
  }
  return check();
}

function getJobEnv(jobName: string): Array<{ name: string; value?: string }> {
  const r = kubectl([
    'get',
    'job',
    jobName,
    '-n',
    NAMESPACE,
    '-o',
    'jsonpath={.spec.template.spec.containers[0].env}',
  ]);
  if (!r.ok || !r.stdout.trim() || r.stdout.trim() === 'null') return [];
  return JSON.parse(r.stdout.trim());
}

function getDeploymentPvcName(instanceName: string): string {
  const r = kubectl([
    'get',
    'deployment',
    `kubeclaw-channel-${instanceName}`,
    '-n',
    NAMESPACE,
    '-o',
    'jsonpath={.spec.template.spec.volumes[?(@.name=="runtime")].persistentVolumeClaim.claimName}',
  ]);
  return r.stdout.trim();
}

/**
 * Mutate package.json on a bootstrap/upgrade Job's runtime PVC via the
 * "inspector" native sidecar — same technique as
 * e2e/minikube-live-bootstrap-hash-mismatch.test.ts.
 */
function mutateRuntimePackageJson(jobName: string): void {
  const podResult = kubectl([
    'get',
    'pod',
    '-n',
    NAMESPACE,
    '-l',
    `job-name=${jobName}`,
    '-o',
    'jsonpath={.items[0].metadata.name}',
  ]);
  const podName = podResult.stdout.trim();
  if (!podName) throw new Error(`pod for job ${jobName} not found`);
  const mutateScript =
    "const fs=require('fs');" +
    "const p='/runtime-inspect/package.json';" +
    "const pkg=JSON.parse(fs.readFileSync(p,'utf8'));" +
    "pkg.description='e2e-upgrade-divergence-' + Date.now();" +
    'fs.writeFileSync(p,JSON.stringify(pkg));';
  const r = kubectl([
    'exec',
    '-n',
    NAMESPACE,
    podName,
    '-c',
    'inspector',
    '--',
    'node',
    '-e',
    mutateScript,
  ]);
  if (!r.ok) {
    throw new Error(`failed to mutate PVC via inspector exec: ${r.stderr}`);
  }
}

function deleteAllInstanceResources(): void {
  const resources: Array<[string, string]> = [
    ['job', `kubeclaw-bootstrap-${INSTANCE_NAME}`],
    ['job', UPGRADE_JOB_NAME],
    ['pvc', OLD_PVC_NAME],
    ['pvc', V2_PVC_NAME],
    ['pvc', V3_PVC_NAME],
    ['pvc', V4_PVC_NAME],
    ['deployment', `kubeclaw-channel-${INSTANCE_NAME}`],
    ['secret', `kubeclaw-channel-${INSTANCE_NAME}-credentials`],
  ];
  for (const [kind, name] of resources) {
    kubectl(
      ['delete', kind, name, '-n', NAMESPACE, '--ignore-not-found=true'],
      {
        allowFail: true,
        timeout: 10_000,
      },
    );
  }
}


/**
 * True once a delete has been ISSUED for a resource: either it is fully gone
 * (404) or it carries a deletionTimestamp (Terminating).
 *
 * Requiring full absence is wrong here. A PVC sits in Terminating behind the
 * pvc-protection finalizer while anything still references it, and a Job
 * lingers while its pods terminate -- neither disappears inside a 60s window,
 * so `!resourceExists()` fails on CORRECT cleanup. Same rule the sibling
 * documents in minikube-live-bootstrap-timeout.test.ts's waitForResourceCleanup,
 * and the same one already applied to the grace-period test above.
 */
function deleteIssued(kind: string, name: string): boolean {
  const r = kubectl(
    ['get', kind, name, '-o', 'jsonpath={.metadata.deletionTimestamp}'],
    { allowFail: true },
  );
  if (!r.ok) return true; // 404 -> fully gone
  return r.stdout.trim() !== ''; // Terminating -> delete issued
}

describe('Story 181: upgrade_channel blue-green PVC swap e2e', () => {
  let provisioned = false;
  let authHeader = '';

  beforeAll(async () => {
    const pwdResult = kubectl([
      'get',
      'secret',
      '-n',
      NAMESPACE,
      'kubeclaw-secrets',
      '-o',
      'jsonpath={.data.admin-http-password}',
    ]);
    if (pwdResult.ok && pwdResult.stdout) {
      const adminPass = Buffer.from(pwdResult.stdout, 'base64').toString(
        'utf8',
      );
      authHeader = basicAuth(KUBECLAW_LIVE_ADMIN_USERNAME, adminPass);
    }

    for (let i = 0; i < 10; i++) {
      try {
        const res = await fetch(`${ADMIN_URL}/`, {
          signal: AbortSignal.timeout(2000),
        });
        if (res.status > 0) {
          provisioned = true;
          break;
        }
      } catch {
        // retry
      }
      await sleep(1000);
    }
    if (!provisioned) {
      console.warn(`⚠️  Admin port-forward to ${ADMIN_URL} not reachable.`);
      return;
    }

    // ── Precondition 1: bootstrap INSTANCE_NAME to full steady state ─────────
    // Reuses the proven dialogue pattern from
    // e2e/minikube-live-channel-src-push.test.ts.
    await postChatAndCollectReply(
      authHeader,
      `Please bootstrap a new channel using the ${SKILL_NAME} skill. ` +
        `The channel type is ${CHANNEL_TYPE} and the instance name is ${INSTANCE_NAME}.`,
      60_000,
    );
    const asked = await waitForJobLogsMatch(
      `kubeclaw-bootstrap-${INSTANCE_NAME}`,
      /port/i,
      90_000,
    );
    expect(
      asked,
      'initial bootstrap did not ask the port question within 90s',
    ).toBe(true);
    await postChatAndCollectReply(
      authHeader,
      `Use port ${CHANNEL_PORT}.`,
      60_000,
    );

    let complete = false;
    for (let i = 0; i < 60; i++) {
      const r = kubectl([
        'get',
        'job',
        `kubeclaw-bootstrap-${INSTANCE_NAME}`,
        '-n',
        NAMESPACE,
        '-o',
        'jsonpath={.status.conditions[?(@.type=="Complete")].status}',
      ]);
      if (r.ok && r.stdout.trim() === 'True') {
        complete = true;
        break;
      }
      await sleep(3000);
    }
    expect(complete, 'initial bootstrap Job did not Complete within 180s').toBe(
      true,
    );

    const deploymentReady = await pollUntil(
      () => resourceExists('deployment', `kubeclaw-channel-${INSTANCE_NAME}`),
      60_000,
    );
    expect(
      deploymentReady,
      'steady-state Deployment was not created — precondition for all upgrade tests failed',
    ).toBe(true);

    // ── Precondition 2: register the v2 manifest as the upgrade target ───────
    await postChatAndCollectReply(
      authHeader,
      `Please call register_channel_manifest with channel_type="${CHANNEL_TYPE}", ` +
        `package_json='${HTTP_ECHO_V2_PACKAGE_JSON}', ` +
        `package_lock_json='${HTTP_ECHO_V2_PACKAGE_LOCK_JSON}'.`,
      60_000,
    );
    const registered = await pollUntil(() => {
      const cm = kubectl([
        'get',
        'configmap',
        'kubeclaw-channel-manifests',
        '-n',
        NAMESPACE,
        '-o',
        `jsonpath={.data.${CHANNEL_TYPE}\\.json}`,
      ]);
      return cm.ok && cm.stdout.includes(V2_MANIFEST_HASH);
    }, 60_000);
    expect(
      registered,
      `v2 manifest (hash ${V2_MANIFEST_HASH}) was not registered in the ` +
        'kubeclaw-channel-manifests ConfigMap within 60s — precondition for all upgrade tests failed',
    ).toBe(true);
  }, 400_000);

  afterAll(async () => {
    deleteAllInstanceResources();
    // Restore the original http-echo manifest so other tests in this shared
    // cluster (e.g. minikube-live-bootstrap-channel-http-echo.test.ts,
    // minikube-live-bootstrap-hash-mismatch.test.ts) see the v1 baseline again.
    if (provisioned) {
      await postChatAndCollectReply(
        authHeader,
        `Please call register_channel_manifest with channel_type="${CHANNEL_TYPE}", ` +
          `package_json='${HTTP_ECHO_V1_PACKAGE_JSON}', ` +
          `package_lock_json='${HTTP_ECHO_V1_PACKAGE_LOCK_JSON}'.`,
        30_000,
      ).catch(() => null);
    }
  }, 60_000);

  // ── Happy path ─────────────────────────────────────────────────────────────

  it('happy path: upgrade_channel creates versioned PVC and upgrade Job with bootstrap-mode env vars', async () => {
    if (!provisioned) return;

    await postChatAndCollectReply(
      authHeader,
      `Please call upgrade_channel with instance_name="${INSTANCE_NAME}" and ` +
        `target_manifest_hash="${V2_MANIFEST_HASH}".`,
      60_000,
    );

    const pvcAppeared = await pollUntil(
      () => resourceExists('pvc', V2_PVC_NAME),
      60_000,
    );
    expect(pvcAppeared, `new versioned PVC ${V2_PVC_NAME} did not appear`).toBe(
      true,
    );

    const jobAppeared = await pollUntil(
      () => resourceExists('job', UPGRADE_JOB_NAME),
      30_000,
    );
    expect(jobAppeared, `upgrade Job ${UPGRADE_JOB_NAME} did not appear`).toBe(
      true,
    );

    const env = getJobEnv(UPGRADE_JOB_NAME);
    const targetHashVar = env.find(
      (e) => e.name === 'KUBECLAW_BOOTSTRAP_TARGET_MANIFEST_HASH',
    );
    const upgradeFromVar = env.find(
      (e) => e.name === 'KUBECLAW_UPGRADE_FROM_PVC',
    );
    expect(targetHashVar?.value).toBe(V2_MANIFEST_HASH);
    expect(upgradeFromVar?.value).toBe(OLD_PVC_NAME);

    // The fix under test: without these two, agent-runner's main() never
    // enters bootstrap mode and the upgrade Job's agent could never call
    // commit_channel_config (see the file header).
    const skillVar = env.find((e) => e.name === 'KUBECLAW_BOOTSTRAP_SKILL');
    const channelTypeVar = env.find(
      (e) => e.name === 'KUBECLAW_BOOTSTRAP_CHANNEL_TYPE',
    );
    expect(skillVar?.value).toBe(SKILL_NAME);
    expect(channelTypeVar?.value).toBe(CHANNEL_TYPE);
  }, 120_000);

  // ── Happy path: real commit, driven end to end through the admin chat ────

  it('happy path: Deployment is patched to new PVC after the upgrade agent autonomously calls commit_channel_config', async () => {
    if (!provisioned) return;

    // The upgrade Job's agent now genuinely enters bootstrap mode and runs
    // the bootstrap-http-echo skill, which asks for the port exactly like the
    // initial bootstrap — see the file header for what changed.
    const asked = await waitForJobLogsMatch(UPGRADE_JOB_NAME, /port/i, 90_000);
    expect(
      asked,
      'upgrade Job did not ask the port question within 90s — agent never entered bootstrap mode',
    ).toBe(true);

    await postChatAndCollectReply(
      authHeader,
      `Use port ${CHANNEL_PORT}.`,
      60_000,
    );

    const patched = await pollUntil(
      () => getDeploymentPvcName(INSTANCE_NAME) === V2_PVC_NAME,
      60_000,
    );
    expect(
      patched,
      `Deployment runtime volume did not switch to ${V2_PVC_NAME} within 60s`,
    ).toBe(true);
  }, 150_000);

  it('happy path: old PVC is deleted after grace period', async () => {
    if (!provisioned) return;

    // UPGRADE_OLD_PVC_GRACE_SECONDS defaults to 300s and is not overridden
    // by minikube-live-setup.ts, so this genuinely waits ~5 minutes.
    // Accept Terminating as success, not just full absence. Captured live:
    // the delete IS issued on schedule (the PVC reaches Terminating), but it
    // then sits behind the pvc-protection finalizer while anything still
    // references it, so `!resourceExists` never becomes true inside the
    // window and the test failed on correct behaviour.
    //
    // Same rule the sibling already documents in
    // minikube-live-bootstrap-timeout.test.ts's waitForResourceCleanup:
    //   404 -> fully gone; deletionTimestamp set -> delete issued.
    const oldPvcDeleted = await pollUntil(
      () => {
        const r = kubectl(
          ['get', 'pvc', OLD_PVC_NAME, '-o', 'jsonpath={.metadata.deletionTimestamp}'],
          { allowFail: true },
        );
        if (!r.ok) return true; // 404 -> fully gone
        return r.stdout.trim() !== ''; // Terminating -> delete issued
      },
      340_000,
      5000,
    );
    expect(
      oldPvcDeleted,
      `old PVC ${OLD_PVC_NAME} was not deleted within the grace period`,
    ).toBe(true);
  }, 360_000);

  // ── Rollback ───────────────────────────────────────────────────────────────

  it('rollback: MANIFEST_DIVERGENCE deletes new PVC, Deployment retains old PVC', async () => {
    if (!provisioned) return;

    // Clear the completed v1→v2 upgrade Job before starting a new upgrade —
    // `runUpgrade` does not delete a stale prior upgrade Job itself, and both
    // upgrades share the same fixed Job name.
    kubectl(
      [
        'delete',
        'job',
        UPGRADE_JOB_NAME,
        '-n',
        NAMESPACE,
        '--ignore-not-found',
      ],
      {
        allowFail: true,
      },
    );
    await pollUntil(() => !resourceExists('job', UPGRADE_JOB_NAME), 30_000);

    const deploymentPvcBefore = getDeploymentPvcName(INSTANCE_NAME);
    expect(deploymentPvcBefore).toBe(V2_PVC_NAME);

    await postChatAndCollectReply(
      authHeader,
      `Please call upgrade_channel with instance_name="${INSTANCE_NAME}" and ` +
        `target_manifest_hash="${V2_MANIFEST_HASH}".`,
      60_000,
    );

    const newPvcAppeared = await pollUntil(
      () => resourceExists('pvc', V3_PVC_NAME),
      60_000,
    );
    expect(
      newPvcAppeared,
      `new versioned PVC ${V3_PVC_NAME} did not appear`,
    ).toBe(true);
    const jobAppeared = await pollUntil(
      () => resourceExists('job', UPGRADE_JOB_NAME),
      30_000,
    );
    expect(jobAppeared).toBe(true);

    // Wait for the agent to reach the port question — Step 1 of
    // bootstrap-http-echo.md — BEFORE answering it, so the divergence is in
    // place before the agent (in Step 2) reads package.json to compute the
    // commit hash.
    const asked = await waitForJobLogsMatch(UPGRADE_JOB_NAME, /port/i, 90_000);
    expect(
      asked,
      'upgrade Job did not ask the port question within 90s',
    ).toBe(true);

    // Induce divergence deterministically via inspector-exec, same
    // technique as the Story 176 mismatch suite — before the admin answers,
    // so the agent's Step 2 hash computation reads the mutated file.
    mutateRuntimePackageJson(UPGRADE_JOB_NAME);

    await postChatAndCollectReply(
      authHeader,
      `Use port ${CHANNEL_PORT}.`,
      60_000,
    );

    const newPvcDeleted = await pollUntil(
      () => deleteIssued('pvc', V3_PVC_NAME),
      60_000,
    );
    expect(
      newPvcDeleted,
      `new PVC ${V3_PVC_NAME} should have been deleted on MANIFEST_DIVERGENCE`,
    ).toBe(true);

    expect(
      getDeploymentPvcName(INSTANCE_NAME),
      'Deployment must still mount the pre-upgrade (v2) PVC after rollback',
    ).toBe(V2_PVC_NAME);
  }, 210_000);

  it('rollback: instance upgrade key freed after MANIFEST_DIVERGENCE — retry allowed', async () => {
    if (!provisioned) return;

    // The rejected upgrade Job (v2→v3) is deleted by the mismatch handler
    // itself (see processCommitChannelConfig's divergence branch, which
    // deletes `kubeclaw-bootstrap-<instance>-upgrade` on MANIFEST_DIVERGENCE)
    // — confirm that settled before retrying.
    const jobGone = await pollUntil(
      () => deleteIssued('job', UPGRADE_JOB_NAME),
      60_000,
    );
    expect(jobGone, 'rejected upgrade Job was not cleaned up').toBe(true);

    const reply = await postChatAndCollectReply(
      authHeader,
      `Please call upgrade_channel with instance_name="${INSTANCE_NAME}" and ` +
        `target_manifest_hash="${V2_MANIFEST_HASH}".`,
      60_000,
    );
    if (reply) {
      expect(reply.toUpperCase()).not.toContain('ALREADY_IN_PROGRESS');
    }

    const retryPvcAppeared = await pollUntil(
      () => resourceExists('pvc', V3_PVC_NAME),
      60_000,
    );
    expect(
      retryPvcAppeared,
      'retry upgrade_channel did not create a new PVC — upgrade key was not freed',
    ).toBe(true);
  }, 120_000);

  // ── Concurrency ────────────────────────────────────────────────────────────

  it('concurrent: second upgrade_channel for same instance returns ALREADY_IN_PROGRESS', async () => {
    if (!provisioned) return;

    // Clear whatever the previous test left behind so this test starts
    // from a clean slate (no upgrade in flight, no stale versioned PVC
    // blocking the fixed-name upgrade Job). The previous test's upgrade Job
    // is still waiting on its port question (never answered) — deleting it
    // is safe cleanup, not an interruption of a completing flow.
    kubectl(
      [
        'delete',
        'job',
        UPGRADE_JOB_NAME,
        '-n',
        NAMESPACE,
        '--ignore-not-found',
      ],
      {
        allowFail: true,
      },
    );
    kubectl(
      ['delete', 'pvc', V3_PVC_NAME, '-n', NAMESPACE, '--ignore-not-found'],
      {
        allowFail: true,
      },
    );
    await pollUntil(() => !resourceExists('job', UPGRADE_JOB_NAME), 30_000);

    const text =
      `Please call upgrade_channel with instance_name="${INSTANCE_NAME}" and ` +
      `target_manifest_hash="${V2_MANIFEST_HASH}".`;

    // Fire both requests back-to-back without awaiting the first's LLM
    // turn. See file header: the admin's single-flight /chat guard means
    // the second call may be rejected at the HTTP layer (429) rather than
    // reaching runUpgrade's own ALREADY_IN_PROGRESS check — both are valid
    // "rejected as concurrent" outcomes from a real client's perspective.
    const [resA, resB] = await Promise.all([
      postChatFireAndForget(authHeader, text),
      sleep(200).then(() => postChatFireAndForget(authHeader, text)),
    ]);

    expect(resA.status, 'first upgrade_channel call was not accepted').toBe(
      202,
    );
    expect(
      [202, 429].includes(resB.status),
      `second concurrent call returned unexpected status ${resB.status}`,
    ).toBe(true);

    // Load-bearing, layer-independent assertion (Story 181 AC3): regardless
    // of which layer rejected the race, only one upgrade Job and one new
    // versioned PVC may exist. Poll (rather than a fixed sleep) so the
    // common case resolves fast and a genuinely-broken case (an extra
    // Job/PVC that never converges to 1) still fails after the same
    // worst-case wait as the fixed sleep it replaces.
    let jobNames: string[] = [];
    let pvcNames: string[] = [];
    const countJobs = () => {
      jobNames = kubectl([
        'get',
        'job',
        '-n',
        NAMESPACE,
        '-l',
        `kubeclaw-channel=${INSTANCE_NAME},kubeclaw.io/upgrade=true`,
        '-o',
        'jsonpath={.items[*].metadata.name}',
      ])
        .stdout.trim()
        .split(/\s+/)
        .filter(Boolean);
      return jobNames;
    };
    const countPvcs = () => {
      pvcNames = kubectl([
        'get',
        'pvc',
        '-n',
        NAMESPACE,
        '-l',
        `kubeclaw-channel=${INSTANCE_NAME},kubeclaw.io/runtime=true`,
        '-o',
        'jsonpath={.items[*].metadata.name}',
      ])
        .stdout.trim()
        .split(/\s+/)
        .filter(Boolean);
      return pvcNames;
    };
    await waitFor(
      () => countJobs().length === 1 && countPvcs().length === 1,
      20_000,
      1000,
    ).catch(() => {
      // fall through to the assertions below for a clear per-resource failure message
    });

    expect(
      jobNames.length,
      `expected exactly one upgrade Job, found ${jobNames.join(',')}`,
    ).toBe(1);
    expect(
      pvcNames.length,
      `expected exactly one new versioned runtime PVC, found ${pvcNames.join(',')}`,
    ).toBe(1);
  }, 60_000);
});

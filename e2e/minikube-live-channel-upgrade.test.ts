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
 * MANIFEST_DIVERGENCE is induced on the REGISTRY side, not the PVC side. The
 * orchestrator's commit check compares the hash it computes from the Job's
 * PVC against the `manifestHash` it reads from the kubeclaw-channel-manifests
 * ConfigMap at commit time. This test patches that ConfigMap entry's
 * `manifestHash` to a value the staged files cannot match, so the commit is
 * rejected no matter what the upgrade agent does -- then restores it.
 *
 * Why not mutate the PVC through the inspector sidecar, as
 * e2e/minikube-live-bootstrap-hash-mismatch.test.ts does? Five live runs
 * showed that an UPGRADE agent behaves three different ways, none of which a
 * test can force: it commits before any mutation can land (it gets PORT from
 * the credentials Secret via envFrom -- Story 181 AC4 -- so there is no
 * ask_admin pause to hide behind; captured commit 7 s after container start);
 * it asks the port question anyway and commits blind; or it inspects the
 * staged files, notices the divergence, REPAIRS package.json from the mounted
 * manifest and commits a matching hash (captured: "The runtime PVC files have
 * diverged ... I'll reconcile"). The registry-side lever is the only one the
 * agent cannot undo, and it exercises the identical rollback branch.
 *
 * `driveUpgrade()` lets an upgrade Job run to its outcome, answering the port
 * question only if the agent asks.
 *
 * minikube-live-setup.ts sets `upgradeOldPvcGraceSeconds=30` (production
 * default 300 s) so the grace-period test can watch the old PVC really get
 * deleted — an earlier version of this file "passed" that test in 212 ms
 * because its probe queried the wrong namespace.
 *
 * Ordering contract: every test leaves the instance in a state the next one
 * can build on WITHOUT reaching under the orchestrator with kubectl. Deleting
 * the upgrade Job by hand left the orchestrator's in-memory upgrade lock held
 * (ALREADY_IN_PROGRESS forever) — that was the product defect behind this
 * file's long-standing last failure, now fixed in bootstrap-runner.ts, but the
 * tests no longer depend on racing it.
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
import { postChat429Retry } from './lib/admin-chat.js';
import { runAdminToolHttp } from './lib/admin-tool-http.js';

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

  const chatRes = await postChat429Retry(`${ADMIN_URL}/chat`, {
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
  const res = await postChat429Retry(`${ADMIN_URL}/chat`, {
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

/** Exists AND is not Terminating -- `resourceExists` alone is true for a PVC mid-delete. */
function liveResource(kind: string, name: string): boolean {
  const r = kubectl([
    'get', kind, name, '-n', NAMESPACE, '--ignore-not-found=true',
    '-o', 'jsonpath={.metadata.name}{"|"}{.metadata.deletionTimestamp}',
  ]);
  return r.ok && r.stdout.trim() === `${name}|`;
}

/** Job has a terminal status (succeeded or failed > 0). */
function jobFinished(name: string): boolean {
  const r = kubectl([
    'get', 'job', name, '-n', NAMESPACE, '--ignore-not-found=true',
    '-o', 'jsonpath={.status.succeeded}{"|"}{.status.failed}',
  ]);
  if (!r.ok) return false;
  const [s, f] = r.stdout.trim().split('|');
  return Number(s) > 0 || Number(f) > 0;
}

const MANIFESTS_CONFIGMAP = 'kubeclaw-channel-manifests';

/** Raw JSON string of the ConfigMap entry for a channel type. */
function readManifestEntry(channelType: string): string {
  const r = kubectl([
    'get', 'configmap', MANIFESTS_CONFIGMAP, '-n', NAMESPACE,
    // Same escaping as the beforeAll registration poll: `\\.` so the dot in
    // the key reaches kubectl as a literal, not a path separator.
    '-o', `jsonpath={.data.${channelType}\\.json}`,
  ]);
  if (!r.ok || !r.stdout.trim()) {
    throw new Error(`manifest entry for ${channelType} not found: ${r.stderr}`);
  }
  return r.stdout;
}

/** Overwrite the ConfigMap entry for a channel type with a raw JSON string. */
function writeManifestEntry(channelType: string, raw: string): void {
  const r = kubectl([
    'patch', 'configmap', MANIFESTS_CONFIGMAP, '-n', NAMESPACE,
    '--type=merge', '-p',
    JSON.stringify({ data: { [`${channelType}.json`]: raw } }),
  ]);
  if (!r.ok) throw new Error(`failed to patch manifest entry: ${r.stderr}`);
}

/**
 * Let an in-flight upgrade Job run until `done()` holds. The upgrade agent
 * gets PORT from the credentials Secret (Story 181 AC4) and usually commits
 * without asking; if it does ask, answer once so it can proceed.
 */
async function driveUpgrade(
  authHeader: string,
  done: () => boolean,
  timeoutMs: number,
): Promise<boolean> {
  const deadline = Date.now() + timeoutMs;
  let answered = false;
  let restarted = false;
  while (Date.now() < deadline) {
    if (done()) return true;
    // The upgrade agent's own model occasionally ends its loop without
    // committing (full-suite run 6: Job created, `Job completed successfully`
    // 111 s later, no commit, no question -- cause 52). If the Job has
    // finished and the outcome is not there, start the upgrade again once
    // through /tools; runUpgrade reaps the finished prior Job itself.
    if (!restarted && jobFinished(UPGRADE_JOB_NAME)) {
      restarted = true;
      answered = false;
      console.warn('upgrade Job finished without the expected outcome; re-running upgrade_channel once');
      const r = runAdminToolHttp('upgrade_channel', {
        instance_name: INSTANCE_NAME,
        target_manifest_hash: V2_MANIFEST_HASH,
      });
      if (!r.ok) throw new Error(`upgrade_channel restart failed: ${r.stderr}`);
      await sleep(3000);
      continue;
    }
    if (!answered) {
      const logs = kubectl([
        'logs', '-n', NAMESPACE, `job/${UPGRADE_JOB_NAME}`, '--tail=200',
      ]);
      // Only the port question gets the canned answer. After a rejected
      // commit the agent may ask what to do next; answering THAT with a port
      // number is noise (captured run 7), and the Job is already being
      // deleted by the divergence handler at that point.
      if (logs.ok && /\[bootstrap\] ask_admin:[^\n]*\bport\b/i.test(logs.stdout)) {
        answered = true;
        await postChatAndCollectReply(
          authHeader,
          `Use port ${CHANNEL_PORT}.`,
          60_000,
        );
        continue;
      }
    }
    await sleep(3000);
  }
  return done();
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
    // --wait=false: a PVC behind its protection finalizer blocks `kubectl
    // delete` for its full timeout; eight of those overran the 60 s hook budget.
    kubectl(
      ['delete', kind, name, '-n', NAMESPACE, '--ignore-not-found=true', '--wait=false'],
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
// NOTE: `-n NAMESPACE` is load-bearing. Without it kubectl queries the
// context's default namespace, gets a 404 for every name, and this returns
// true unconditionally -- the grace-period test passed in 212 ms against a
// 300 s grace period before this was noticed (2026-09-01).
function deleteIssued(kind: string, name: string): boolean {
  const r = kubectl(
    ['get', kind, name, '-n', NAMESPACE, '-o', 'jsonpath={.metadata.deletionTimestamp}'],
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
  }, 120_000);

  // ── Happy path ─────────────────────────────────────────────────────────────

  it('happy path: upgrade_channel creates versioned PVC and upgrade Job with bootstrap-mode env vars', async () => {
    if (!provisioned) return;

    // Fire-and-forget: everything asserted below is cluster state. Waiting
    // for the assistant's SSE reply cost a full 60 s in runs where the admin
    // turn ran long, and pushed later probes past the window they watch.
    const accepted = await postChatFireAndForget(
      authHeader,
      `Please call upgrade_channel with instance_name="${INSTANCE_NAME}" and ` +
        `target_manifest_hash="${V2_MANIFEST_HASH}".`,
    );
    expect(accepted.status, 'upgrade_channel chat was not accepted').toBe(202);

    const pvcAppeared = await pollUntil(
      () => resourceExists('pvc', V2_PVC_NAME),
      90_000,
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
    // The target hash reaches runUpgrade by way of the admin LLM re-typing a
    // 64-hex string into a tool call, and once in six live runs it changed
    // one character. The value is advisory (the commit check reads the
    // registry), so assert the plumbing -- present, hex, right length -- not
    // the LLM's transcription.
    expect(targetHashVar?.value).toMatch(/^[0-9a-f]{64}$/);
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

    // The upgrade Job's agent enters bootstrap mode and runs the
    // bootstrap-http-echo skill; with PORT already in its env it normally
    // commits on its own (see the file header).
    const patched = await driveUpgrade(
      authHeader,
      () => getDeploymentPvcName(INSTANCE_NAME) === V2_PVC_NAME,
      120_000,
    );
    expect(
      patched,
      `Deployment runtime volume did not switch to ${V2_PVC_NAME} within 120s`,
    ).toBe(true);
  }, 150_000);

  it('happy path: old PVC is deleted after grace period', async () => {
    if (!provisioned) return;

    // Grace is 30 s here (upgradeOldPvcGraceSeconds in minikube-live-setup.ts).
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
          ['get', 'pvc', OLD_PVC_NAME, '-n', NAMESPACE, '-o', 'jsonpath={.metadata.deletionTimestamp}'],
          { allowFail: true },
        );
        if (!r.ok) return true; // 404 -> fully gone
        return r.stdout.trim() !== ''; // Terminating -> delete issued
      },
      90_000,
      3000,
    );
    expect(
      oldPvcDeleted,
      `old PVC ${OLD_PVC_NAME} was not deleted within the grace period`,
    ).toBe(true);
  }, 120_000);

  // ── Rollback ───────────────────────────────────────────────────────────────

  it('rollback: MANIFEST_DIVERGENCE deletes new PVC, Deployment retains old PVC', async () => {
    if (!provisioned) return;

    // The v1→v2 upgrade Job shares this upgrade's fixed Job name. runUpgrade
    // reaps a FINISHED prior Job itself (and fails closed on an active one),
    // so just make sure the previous one has actually finished.
    const priorFinished = await pollUntil(
      () => jobFinished(UPGRADE_JOB_NAME),
      60_000,
    );
    expect(priorFinished, 'v1→v2 upgrade Job did not finish').toBe(true);

    const deploymentPvcBefore = getDeploymentPvcName(INSTANCE_NAME);
    expect(deploymentPvcBefore).toBe(V2_PVC_NAME);

    // Make the registry's expected hash unreachable for the staged files (see
    // the file header for why the divergence is induced here). Restored in
    // `finally` so the retry test that follows can commit.
    const originalEntry = readManifestEntry(CHANNEL_TYPE);
    const entry = JSON.parse(originalEntry) as { manifestHash: string };
    expect(entry.manifestHash).toBe(V2_MANIFEST_HASH);
    writeManifestEntry(
      CHANNEL_TYPE,
      JSON.stringify({ ...entry, manifestHash: 'f'.repeat(64) }),
    );
    try {
      const accepted = await postChatFireAndForget(
        authHeader,
        `Please call upgrade_channel with instance_name="${INSTANCE_NAME}" and ` +
          `target_manifest_hash="${V2_MANIFEST_HASH}".`,
      );
      expect(accepted.status, 'upgrade_channel chat was not accepted').toBe(202);

      const newPvcAppeared = await pollUntil(
        () => resourceExists('pvc', V3_PVC_NAME),
        90_000,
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

      const newPvcDeleted = await driveUpgrade(
        authHeader,
        () => deleteIssued('pvc', V3_PVC_NAME),
        150_000,
      );
      expect(
        newPvcDeleted,
        `new PVC ${V3_PVC_NAME} should have been deleted on MANIFEST_DIVERGENCE`,
      ).toBe(true);

      expect(
        getDeploymentPvcName(INSTANCE_NAME),
        'Deployment must still mount the pre-upgrade (v2) PVC after rollback',
      ).toBe(V2_PVC_NAME);
    } finally {
      writeManifestEntry(CHANNEL_TYPE, originalEntry);
    }
  }, 300_000);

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

    const accepted = await postChatFireAndForget(
      authHeader,
      `Please call upgrade_channel with instance_name="${INSTANCE_NAME}" and ` +
        `target_manifest_hash="${V2_MANIFEST_HASH}".`,
    );
    expect(accepted.status, 'retry chat was not accepted').toBe(202);

    // The rejected v3 PVC may still be Terminating when the retry lands;
    // runUpgrade must wait it out and create a FRESH v3, not reuse the dying
    // one (captured live: reuse -> Job pod Pending forever). So require a live
    // PVC and a running upgrade Job, not mere existence.
    const retried = await pollUntil(
      () =>
        liveResource('pvc', V3_PVC_NAME) &&
        resourceExists('job', UPGRADE_JOB_NAME),
      120_000,
    );
    expect(
      retried,
      'retry upgrade_channel did not create a live new PVC + Job — upgrade key not freed or Terminating PVC reused',
    ).toBe(true);
  }, 240_000);

  // ── Concurrency ────────────────────────────────────────────────────────────

  it('concurrent: second upgrade_channel for same instance returns ALREADY_IN_PROGRESS', async () => {
    if (!provisioned) return;

    // The previous test left the v2→v3 retry waiting on its port question.
    // Finish it the normal way (answer -> commit -> Deployment on v3) so the
    // upgrade lock is released by the product, not by deleting the Job out
    // from under the orchestrator.
    const onV3 = await driveUpgrade(
      authHeader,
      () => getDeploymentPvcName(INSTANCE_NAME) === V3_PVC_NAME,
      150_000,
    );
    expect(onV3, `Deployment did not switch to ${V3_PVC_NAME}`).toBe(true);
    const v3JobDone = await pollUntil(() => jobFinished(UPGRADE_JOB_NAME), 60_000);
    expect(v3JobDone, 'v2→v3 upgrade Job did not finish after commit').toBe(true);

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
    // of which layer rejected the race, exactly one NEW versioned PVC (v4)
    // and one upgrade Job may exist. Counting every `kubeclaw.io/runtime`
    // PVC is wrong by construction -- the Deployment's current v3 carries
    // that label too, and v2 is still inside its deletion grace period.
    const v4Appeared = await pollUntil(
      () => resourceExists('pvc', V4_PVC_NAME),
      90_000,
    );
    expect(v4Appeared, `${V4_PVC_NAME} did not appear`).toBe(true);
    expect(
      resourceExists('pvc', `kubeclaw-channel-${INSTANCE_NAME}-runtime-v5`),
      'a second concurrent upgrade created a v5 PVC',
    ).toBe(false);

    let jobNames: string[] = [];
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
    await waitFor(() => countJobs().length === 1, 20_000, 1000).catch(() => {
      // fall through to the assertion below for a clear failure message
    });

    expect(
      jobNames.length,
      `expected exactly one upgrade Job, found ${jobNames.join(',')}`,
    ).toBe(1);
  }, 400_000);
});

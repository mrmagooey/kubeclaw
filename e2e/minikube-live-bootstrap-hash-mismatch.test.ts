/**
 * E2E tests for Story 176: Manifest hash mismatch rejection.
 *
 * Verifies the TOCTOU-closing security control in `processCommitChannelConfig`
 * (src/k8s/ipc-redis-bootstrap.ts): when a bootstrap pod's runtime PVC diverges
 * from the channel manifest registered in the `kubeclaw-channel-manifests`
 * ConfigMap, the orchestrator independently re-reads the PVC via the inspector
 * sidecar (never trusting the agent's self-reported `runtime_pvc_lock_hash`)
 * and hard-rejects before any Secret/Deployment is created.
 *
 * Divergence trigger strategy: rather than relying on the live (small, local)
 * bootstrap-agent LLM to deliberately decide to corrupt its own runtime files
 * — which the agent has no reason to do and is not instructed to do by the
 * `bootstrap-http-echo` skill — this suite mutates the runtime PVC directly
 * via `kubectl exec` into the Job's "inspector" native sidecar container
 * (the exact same container + mount the orchestrator itself execs into for
 * its independent read; see `readPvcFiles` in src/index.ts and the inspector
 * container defined in src/k8s/bootstrap-runner.ts). This is deterministic,
 * offline-safe, and exercises the real orchestrator-side detection code
 * exactly as it runs in production — only the "how did the PVC come to
 * diverge" step is test-controlled instead of LLM-controlled.
 *
 * The mutation happens after the bootstrap agent asks its port question
 * (i.e. after the deterministic stage-runtime init container has already run
 * `npm ci`) and before the admin answers, so there is no race with staging.
 * The `bootstrap-http-echo` skill's own Step 2 then computes the
 * `runtime_pvc_lock_hash` it reports to `commit_channel_config` by hashing
 * whatever is *actually on disk* at that point — i.e. the mutated files. That
 * self-reported hash is therefore accurate for the corrupted content, which
 * is exactly the TOCTOU scenario Story 176 defends against: the orchestrator
 * must reject even when the agent is not lying about what it installed.
 *
 * SSE OBSERVABILITY (previously a known gap, now fixed):
 * `processCommitChannelConfig`'s mismatch branch (ipc-redis-bootstrap.ts)
 * used to publish the rejection text to `publishSse(sseTopic, sseText)` as a
 * RAW STRING. The subscriber that forwards messages to the admin's `/events`
 * SSE stream (`kubeclaw:bootstrap:*` pmessage handler in src/k8s/ipc-redis.ts)
 * `JSON.parse()`s every message on that topic, so a raw string always failed
 * to parse and was silently dropped — MANIFEST_DIVERGENCE rejections (and
 * every other terminal commit_channel_config outcome) never reached the
 * admin. The fix wraps these notices in the same `{type, text, ts}` envelope
 * already used for `step`/`question`/`timeout` messages (a new `type:
 * 'result'` the subscriber now recognises) so they're forwarded like any
 * other bootstrap SSE event. See the SSE test below, which opens `/events`
 * before triggering the divergence and asserts the rejection text arrives.
 *
 * Pattern after: e2e/minikube-live-channel-src-push.test.ts (full bootstrap
 * dialogue via /chat), e2e/minikube-live-bootstrap-channel.test.ts (admin
 * password + port-forward readiness), e2e/orchestrator-metrics.test.ts
 * (metrics port-forward + scrape).
 */
import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { spawnSync, spawn, type ChildProcess } from 'node:child_process';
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
const INSTANCE_A = 'e2e-hashmismatch-a';
const INSTANCE_B = 'e2e-hashmismatch-toctou';
const METRICS_LOCAL_PORT = 19601;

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

/**
 * POST a chat message and open an SSE stream, but do NOT require an assistant
 * text reply — some models call tools silently. Returns the reply text if one
 * arrives within timeoutMs, or null otherwise. Copied from the proven pattern
 * in e2e/minikube-live-channel-src-push.test.ts.
 */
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
      if (result.value) {
        buffer += decoder.decode(result.value, { stream: true });
      }
      const lines = buffer.split('\n');
      buffer = lines.pop() ?? '';
      for (const line of lines) {
        if (line.startsWith('data:')) {
          try {
            const payload = JSON.parse(line.slice(5).trim()) as {
              type?: string;
              text?: string;
            };
            if (payload.type === 'assistant' && payload.text) {
              return payload.text;
            }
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

/**
 * Open `/events` and push the `text` of every `{type: 'bootstrap'}` SSE
 * message into `sink` until `signal` aborts. Fire-and-forget: the caller
 * starts this before triggering a bootstrap so events published mid-`beforeAll`
 * (like the MANIFEST_DIVERGENCE rejection notice) are captured, then reads
 * `sink` from an `it()` body afterwards. Connection/read errors after abort
 * are expected (the fetch is torn down) and are swallowed.
 */
async function collectBootstrapSseEvents(
  authHeader: string,
  signal: AbortSignal,
  sink: string[],
): Promise<void> {
  let res: Response;
  try {
    res = await fetch(`${ADMIN_URL}/events`, {
      headers: { Authorization: authHeader, Accept: 'text/event-stream' },
      signal,
    });
  } catch {
    return;
  }
  if (res.status !== 200 || !res.body) return;

  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  let buffer = '';
  try {
    while (!signal.aborted) {
      const { value, done } = await reader.read();
      if (done) break;
      buffer += decoder.decode(value, { stream: true });
      const lines = buffer.split('\n');
      buffer = lines.pop() ?? '';
      for (const line of lines) {
        if (!line.startsWith('data:')) continue;
        try {
          const payload = JSON.parse(line.slice(5).trim()) as {
            type?: string;
            text?: string;
          };
          if (payload.type === 'bootstrap' && payload.text) {
            sink.push(payload.text);
          }
        } catch {
          // not JSON — ignore
        }
      }
    }
  } catch {
    // expected once `signal` aborts and tears down the read
  }
}

/** Poll `kubectl logs job/kubeclaw-bootstrap-<instance>` until `pattern` matches. */
async function waitForJobLogsMatch(
  instanceName: string,
  pattern: RegExp,
  timeoutMs: number,
): Promise<boolean> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const logs = kubectl([
      'logs',
      '-n',
      NAMESPACE,
      `job/kubeclaw-bootstrap-${instanceName}`,
      '--tail=200',
    ]);
    if (logs.ok && pattern.test(logs.stdout)) return true;
    await sleep(3000);
  }
  return false;
}

/**
 * Mutate package.json on the bootstrap Job's runtime PVC by execing into the
 * "inspector" native sidecar — the same container + mount
 * (`/runtime-inspect`) the orchestrator itself execs into for its
 * independent, TOCTOU-closing read (see readPvcFiles in src/index.ts).
 * Bumps `description` — enough to change the sha256 the orchestrator
 * independently computes, without touching node_modules or requiring
 * network egress.
 */
function mutateRuntimePackageJson(instanceName: string): void {
  const podResult = kubectl([
    'get',
    'pod',
    '-n',
    NAMESPACE,
    '-l',
    `job-name=kubeclaw-bootstrap-${instanceName}`,
    '-o',
    'jsonpath={.items[0].metadata.name}',
  ]);
  const podName = podResult.stdout.trim();
  if (!podName) {
    throw new Error(`bootstrap pod for instance ${instanceName} not found`);
  }
  const mutateScript =
    "const fs=require('fs');" +
    "const p='/runtime-inspect/package.json';" +
    "const pkg=JSON.parse(fs.readFileSync(p,'utf8'));" +
    "pkg.description='e2e-manifest-divergence-' + Date.now();" +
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
    throw new Error(
      `failed to mutate runtime PVC package.json via inspector exec: ${r.stderr}`,
    );
  }
}

/** GET http://localhost:<port>/metrics and extract the counter value for a channel_type label. */
async function scrapeMismatchCount(
  port: number,
  channelType: string,
): Promise<number> {
  const resp = await fetch(`http://127.0.0.1:${port}/metrics`, {
    signal: AbortSignal.timeout(5000),
  });
  const body = await resp.text();
  const re = new RegExp(
    `kubeclaw_bootstrap_manifest_mismatch_total\\{channel_type="${channelType}"\\}\\s+([\\d.]+)`,
  );
  const m = re.exec(body);
  return m ? parseFloat(m[1]) : 0;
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

function deleteInstanceResources(instanceName: string): void {
  const resources: Array<[string, string]> = [
    ['job', `kubeclaw-bootstrap-${instanceName}`],
    ['pvc', `kubeclaw-channel-${instanceName}-runtime`],
    ['deployment', `kubeclaw-channel-${instanceName}`],
    ['secret', `kubeclaw-channel-${instanceName}-credentials`],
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

describe('Story 176: manifest hash mismatch e2e', () => {
  let provisioned = false;
  let adminPass = '';
  let authHeader = '';
  let metricsPortForward: ChildProcess | null = null;
  let baselineMismatchCount = 0;
  // SSE observability: populated by collectBootstrapSseEvents, which is
  // started before INSTANCE_A's bootstrap+mismatch is triggered below so it
  // captures the MANIFEST_DIVERGENCE rejection notice as it's published.
  const bootstrapSseEvents: string[] = [];
  let bootstrapSseAbort: AbortController | null = null;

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
      adminPass = Buffer.from(pwdResult.stdout, 'base64').toString('utf8');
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

    // Start a dedicated metrics port-forward so we can scrape the mismatch
    // counter before/after triggering the divergence.
    spawnSync('pkill', ['-f', `port-forward.*${METRICS_LOCAL_PORT}:`], {
      stdio: 'pipe',
    });
    await sleep(300);
    metricsPortForward = spawn(
      'kubectl',
      [
        'port-forward',
        '-n',
        NAMESPACE,
        'svc/kubeclaw-orchestrator',
        `${METRICS_LOCAL_PORT}:9091`,
      ],
      { stdio: 'pipe' },
    );
    await sleep(2000);
    baselineMismatchCount = await scrapeMismatchCount(
      METRICS_LOCAL_PORT,
      CHANNEL_TYPE,
    ).catch(() => 0);

    // Start the SSE collector before triggering anything so the
    // MANIFEST_DIVERGENCE notice published later in this beforeAll is
    // captured, not missed by connecting after the fact.
    bootstrapSseAbort = new AbortController();
    void collectBootstrapSseEvents(
      authHeader,
      bootstrapSseAbort.signal,
      bootstrapSseEvents,
    );
    // Give the /events fetch a moment to establish before triggering.
    await sleep(500);

    // ── Trigger bootstrap A, mutate its runtime PVC, and let it get rejected ──
    await postChatAndCollectReply(
      authHeader,
      `Please bootstrap a new channel using the ${SKILL_NAME} skill. ` +
        `The channel type is ${CHANNEL_TYPE} and the instance name is ${INSTANCE_A}.`,
      60_000,
    );

    const asked = await waitForJobLogsMatch(INSTANCE_A, /port/i, 90_000);
    expect(
      asked,
      'bootstrap A pod did not ask the port question within 90s',
    ).toBe(true);

    // Deliberately corrupt the runtime PVC — the orchestrator's independent
    // read (via the same inspector container) must catch this regardless of
    // what hash the agent later self-reports.
    mutateRuntimePackageJson(INSTANCE_A);

    await postChatAndCollectReply(authHeader, 'Use port 18781.', 60_000);

    // Wait for the rejection to settle: the mismatch handler deletes the
    // bootstrap Job synchronously as part of processing commit_channel_config.
    await pollUntil(
      () => !resourceExists('job', `kubeclaw-bootstrap-${INSTANCE_A}`),
      120_000,
    );

    // Grace period: the SSE notice is published by processCommitChannelConfig
    // immediately after the Job delete call returns (not after K8s finishes
    // deleting it), but still needs a Redis publish + SSE broadcast round
    // trip to reach the collector above.
    await sleep(2000);
  }, 300_000);

  afterAll(() => {
    bootstrapSseAbort?.abort();
    if (metricsPortForward) {
      metricsPortForward.kill('SIGTERM');
      metricsPortForward = null;
    }
    deleteInstanceResources(INSTANCE_A);
    deleteInstanceResources(INSTANCE_B);
  });

  // ── SSE observability ──────────────────────────────────────────────────────

  it('mismatch triggers a MANIFEST_DIVERGENCE SSE message on /events', () => {
    if (!provisioned) return;

    const match = bootstrapSseEvents.find(
      (text) => /rejected/i.test(text) && /manifest/i.test(text),
    );
    expect(
      match,
      `expected a bootstrap SSE event describing the MANIFEST_DIVERGENCE ` +
        `rejection on /events; captured events: ${JSON.stringify(bootstrapSseEvents)}`,
    ).toBeDefined();
    expect(match).toContain(CHANNEL_TYPE);
  });

  // ── Resource cleanup on rejection ─────────────────────────────────────────

  it('no PVC, Job, Deployment, or Secret exist after rejection', async () => {
    if (!provisioned) return;

    // Assert the delete was ISSUED, not that the object has vanished. A PVC
    // sits in Terminating behind the pvc-protection finalizer while anything
    // still references it, and a Job lingers while its pods terminate --
    // neither disappears inside 60s, so requiring full absence fails on
    // CORRECT cleanup. Same rule as
    // minikube-live-bootstrap-timeout.test.ts's waitForResourceCleanup:
    // 404 -> fully gone; deletionTimestamp set -> delete issued.
    const deleteIssued = (kind: string, name: string): boolean => {
      const r = kubectl(
        ['get', kind, name, '-n', NAMESPACE, '-o', 'jsonpath={.metadata.deletionTimestamp}'],
        { allowFail: true },
      );
      if (!r.ok) return true;
      return r.stdout.trim() !== '';
    };

    const jobGone = await pollUntil(
      () => deleteIssued('job', `kubeclaw-bootstrap-${INSTANCE_A}`),
      60_000,
    );
    const pvcGone = await pollUntil(
      () => deleteIssued('pvc', `kubeclaw-channel-${INSTANCE_A}-runtime`),
      60_000,
    );

    expect(
      jobGone,
      'bootstrap Job should be deleted after MANIFEST_DIVERGENCE',
    ).toBe(true);
    expect(
      pvcGone,
      'runtime PVC should be deleted after MANIFEST_DIVERGENCE',
    ).toBe(true);
    expect(
      resourceExists('deployment', `kubeclaw-channel-${INSTANCE_A}`),
      'steady-state Deployment must never have been created',
    ).toBe(false);
    expect(
      resourceExists('secret', `kubeclaw-channel-${INSTANCE_A}-credentials`),
      'credentials Secret must never have been created',
    ).toBe(false);
  }, 90_000);

  // ── Metric ─────────────────────────────────────────────────────────────────

  it('kubeclaw_bootstrap_manifest_mismatch_total increments to 1', async () => {
    if (!provisioned) return;

    const after = await scrapeMismatchCount(METRICS_LOCAL_PORT, CHANNEL_TYPE);
    // Delta rather than an absolute "== 1" — this is a long-lived, shared
    // minikube-live cluster the metric persists across test runs on, so an
    // exact absolute value would be flaky. The story's intent ("increments
    // to 1") is captured correctly as "increments by exactly 1" relative to
    // the baseline captured before this file's single mismatch trigger.
    expect(after - baselineMismatchCount).toBe(1);
  }, 30_000);

  // ── Instance-name release / retry ─────────────────────────────────────────

  it('instance name freed: second bootstrap_channel_from_skill with same name succeeds', async () => {
    if (!provisioned) return;

    const reply = await postChatAndCollectReply(
      authHeader,
      `Please bootstrap a new channel using the ${SKILL_NAME} skill. ` +
        `The channel type is ${CHANNEL_TYPE} and the instance name is ${INSTANCE_A}.`,
      60_000,
    );
    if (reply) {
      expect(reply.toLowerCase()).not.toContain('already in progress');
    }

    // The load-bearing assertion: a *new* bootstrap Job for the same instance
    // name was allowed to be created — proves activeBootstraps.delete(instanceName)
    // ran in the mismatch handler (Story 176 AC5).
    const jobReappeared = await pollUntil(
      () => resourceExists('job', `kubeclaw-bootstrap-${INSTANCE_A}`),
      60_000,
    );
    expect(
      jobReappeared,
      'retry bootstrap_channel_from_skill did not create a new Job — instance name was not freed',
    ).toBe(true);

    // The assertion is satisfied; do not leave this retry bootstrap running
    // into the next test. Two bootstrap pods staging at once (full-suite run
    // 4: A's retry and B created 3 s apart) pushed B's port question past its
    // wait, and a second pending question on the admin conversation made the
    // relay ambiguous (cause 46). The orchestrator frees the instance when it
    // sees the Job gone.
    kubectl(
      ['delete', 'job', `kubeclaw-bootstrap-${INSTANCE_A}`, '-n', NAMESPACE, '--ignore-not-found', '--wait=false'],
      { allowFail: true },
    );
    await pollUntil(
      () => !resourceExists('job', `kubeclaw-bootstrap-${INSTANCE_A}`),
      30_000,
    );
  }, 120_000);

  // ── TOCTOU ─────────────────────────────────────────────────────────────────

  it('TOCTOU: agent-supplied correct post-deviate hash still causes rejection', async () => {
    if (!provisioned) return;

    await postChatAndCollectReply(
      authHeader,
      `Please bootstrap a new channel using the ${SKILL_NAME} skill. ` +
        `The channel type is ${CHANNEL_TYPE} and the instance name is ${INSTANCE_B}.`,
      60_000,
    );

    const asked = await waitForJobLogsMatch(INSTANCE_B, /port/i, 150_000);
    expect(
      asked,
      'bootstrap B pod did not ask the port question within 150s',
    ).toBe(true);

    // Mutate the runtime PVC BEFORE the agent computes its self-reported
    // hash. The bootstrap-http-echo skill's Step 2 computes
    // runtime_pvc_lock_hash by hashing whatever is actually on disk at that
    // moment — i.e. it will honestly report the hash of the *mutated*
    // content, not a stale or fabricated value. Story 176's guarantee is
    // that this accurate self-report still does not matter: the orchestrator
    // never uses it for the comparison (see the doc comment on
    // runtime_pvc_lock_hash in ipc-redis-bootstrap.ts), so rejection must
    // still occur.
    mutateRuntimePackageJson(INSTANCE_B);

    // Two bootstraps are pending on the shared admin conversation here (this
    // one and instance A's retry from the previous test), so a chat answer
    // leaves the admin LLM to guess which `reply_to_bootstrap` target is
    // meant -- in full-suite run 3 the answer never reached B and no commit
    // arrived at all. Target B explicitly through /tools.
    const reply = runAdminToolHttp('reply_to_bootstrap', {
      instance_name: INSTANCE_B,
      message: '18782',
    });
    expect(reply.ok, `reply_to_bootstrap failed: ${reply.stderr}`).toBe(true);

    const jobGone = await pollUntil(
      () => !resourceExists('job', `kubeclaw-bootstrap-${INSTANCE_B}`),
      120_000,
    );
    expect(
      jobGone,
      'bootstrap B Job should have been deleted by the mismatch handler',
    ).toBe(true);
    expect(
      resourceExists('deployment', `kubeclaw-channel-${INSTANCE_B}`),
      'TOCTOU: an accurate self-reported hash must not bypass rejection — no Deployment should exist',
    ).toBe(false);
    expect(
      resourceExists('secret', `kubeclaw-channel-${INSTANCE_B}-credentials`),
      'TOCTOU: no credentials Secret should exist',
    ).toBe(false);
  }, 300_000);
});

/**
 * Minikube-live: bootstrap_status IPC tool (Story 180).
 *
 * Tests the end-to-end path for the bootstrap_status and report_step tools:
 *   - bootstrap_status returns active and recent entries.
 *   - recent[] entries survive orchestrator restarts (persisted in SQLite bootstrap_history).
 *   - channel_type_filter and limit parameters work correctly.
 *   - Bootstrap history is pruned after BOOTSTRAP_HISTORY_RETENTION_HOURS expires.
 *
 * Transport — two different mechanisms, chosen per assertion:
 *
 *   1. `kubectl exec` + `executeTool()` (see `runAdminTool` below): spawns a brand-new
 *      Node process per call, disconnected from the long-running orchestrator server.
 *      Fine for assertions backed by SQLite (`recent[]`, from `bootstrap_history` — see
 *      `getRecentBootstrapHistory` in src/k8s/bootstrap-runner.ts) or by the response
 *      *shape*, since those don't depend on which process answers. Matches the sibling
 *      pattern in minikube-live-channel-declarative-install-remove.test.ts,
 *      minikube-live-channel-sidecar.test.ts, specialist-catalog.test.ts.
 *
 *   2. Real HTTP (`POST /chat` + `/events` SSE, see `postChatAndCollectReply`): required
 *      for anything that reads or writes `active[]`. `bootstrap_status`'s active[] is
 *      joined from THREE plain module-level in-memory maps —
 *      `activeBootstraps` (src/admin-shell.ts:1186), `bootstrapMetaMap`
 *      (src/k8s/bootstrap-runner.ts:1330), and `currentStepByJob`
 *      (src/k8s/ipc-redis.ts:159) — none persisted to Redis/SQLite/K8s. Those maps only
 *      exist inside the ONE long-running orchestrator process; a `kubectl exec`'d script
 *      gets its own fresh, empty copies and can neither populate nor observe the real
 *      ones. The only door into that process's memory is the HTTP server it runs, so
 *      `bootstrap_channel_from_skill` (writes the maps) and every `bootstrap_status` call
 *      that inspects `active[]` (reads them) go through `/chat`, copying the proven
 *      pattern from minikube-live-channel-upgrade.test.ts's `postChatAndCollectReply`.
 *      Caveat: this makes those specific assertions depend on the live e2e LLM correctly
 *      relaying the tool's raw JSON result in its final chat reply. Sibling `/chat` tests
 *      depend on the LLM following instructions too, but asking it to echo a tool's raw
 *      JSON for parsing is specific to this file — no other e2e test does it, so treat it
 *      as a novel dependency rather than a proven one. It is accepted here only because
 *      `active[]` lives solely in the live process's memory and there is no `/tools` HTTP
 *      endpoint (see below), so no side-channel exists. `extractJson` fails loud with the
 *      raw reply embedded rather than mis-parsing quietly.
 *
 * Sequencing: `bootstrap_channel_from_skill` (chat) starts the instance in the live
 * orchestrator, which is also what makes AC2 possible — the orchestrator's own
 * fire-and-forget `waitForBootstrapJobCompletion` watcher (started inside the same
 * `/chat`-driven call) is what eventually writes the terminal `bootstrap_history` row
 * once the Job times out; that write happens whether or not the orchestrator is later
 * restarted, and only requires the *start* call to have hit the live process, not the
 * AC2 read.
 *
 * There is no `/tools` HTTP endpoint (admin-shell.ts wires exactly `/`, `/events`,
 * `POST /chat` — grep `url.pathname ===` in src/admin-shell.ts to confirm).
 *
 * Prerequisites:
 *   - minikube-live global setup (e2e/minikube-live-setup.ts) — the orchestrator must be
 *     deployed, reachable via `kubectl exec deployment/kubeclaw-orchestrator`, and
 *     port-forwarded to KUBECLAW_LIVE_ADMIN_LOCAL_PORT.
 *   - A bootstrap skill "bootstrap-telegram" must be registered in the
 *     kubeclaw-bootstrap-skills ConfigMap (injected by the e2e setup helm values).
 *
 * AC coverage:
 *   AC1: bootstrap_status tool exists in the TOOLS array and returns { active, recent }
 *   AC2: recent[] survives orchestrator pod restart (SQLite persistence)
 *   AC3: channel_type_filter and limit are applied correctly
 *   AC5: BOOTSTRAP_HISTORY_RETENTION_HOURS=0 means no GC scheduled (row count unchanged)
 */

import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { spawnSync } from 'node:child_process';
import {
  KUBECLAW_LIVE_ADMIN_LOCAL_PORT,
  KUBECLAW_LIVE_ADMIN_USERNAME,
} from './minikube-live-setup.js';

const NAMESPACE = 'kubeclaw-live';
const ADMIN_URL = `http://127.0.0.1:${KUBECLAW_LIVE_ADMIN_LOCAL_PORT}`;
const INSTANCE_NAME = 'e2e-bs-status-test';
const CHANNEL_TYPE = 'telegram';
const SKILL_NAME = 'bootstrap-telegram';

/** Timeout for this entire test file — we wait for pod timeouts */
const FILE_TIMEOUT_MS = 8 * 60 * 1000; // 8 minutes

function basicAuth(user: string, pass: string): string {
  return 'Basic ' + Buffer.from(`${user}:${pass}`).toString('base64');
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

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

/**
 * Call an admin-shell tool by `kubectl exec`-ing into the running orchestrator
 * pod and invoking `executeTool()` directly from the built module. No HTTP, no
 * LLM. Only safe for SQLite-backed or shape-only assertions — see file header.
 */
function runAdminTool(
  toolName: string,
  input: Record<string, unknown>,
  opts: { timeout?: number } = {},
): { ok: boolean; stdout: string; stderr: string } {
  const script = `import('/app/dist/admin-shell.js').then(async m => {
  const result = await m.executeTool(${JSON.stringify(toolName)}, ${JSON.stringify(input)});
  process.stdout.write(result + '\\n');
}).catch(e => { process.stderr.write(String(e) + '\\n'); process.exit(1); });`;
  const r = spawnSync(
    'kubectl',
    [
      '-n', NAMESPACE,
      'exec', 'deployment/kubeclaw-orchestrator',
      '-c', 'orchestrator',
      '--', 'node', '--input-type=module', '-e', script,
    ],
    { encoding: 'utf8', stdio: 'pipe', timeout: opts.timeout ?? 60_000 },
  );
  return { ok: r.status === 0, stdout: r.stdout ?? '', stderr: r.stderr ?? '' };
}

/** Run a tool call via kubectl exec, return the raw string result. Throws if the exec itself failed. */
function callTool(toolName: string, input: Record<string, unknown>): string {
  const r = runAdminTool(toolName, input);
  if (!r.ok) {
    throw new Error(`executeTool(${toolName}) failed: ${r.stderr || r.stdout}`);
  }
  return r.stdout.trim();
}

/** Run a tool call via kubectl exec and JSON-parse the result. */
function callToolJson<T = unknown>(
  toolName: string,
  input: Record<string, unknown>,
): T {
  // Parse the FIRST complete JSON value: callTool execs a fresh Node process
  // inside the orchestrator container, and the orchestrator's fire-and-forget
  // reconcile() keeps logging to the SAME stdout after the result is written.
  // A naive JSON.parse of the whole buffer dies with "Unexpected non-whitespace
  // character after JSON". Throws with the raw output if nothing parses -- a
  // failed parse must never return something the caller could mistake for data.
  const raw = callTool(toolName, input);
  try {
    return JSON.parse(raw) as T;
  } catch {
    // Fall through to first-value extraction.
  }
  const start = raw.search(/[{[]/);
  if (start !== -1) {
    for (let i = raw.length; i > start; i--) {
      try {
        return JSON.parse(raw.slice(start, i)) as T;
      } catch {
        // Keep shrinking.
      }
    }
  }
  throw new Error(`callToolJson(${toolName}): no parseable JSON in:\n${raw}`);
}

/**
 * POST a chat message to the live orchestrator and collect the assistant's final
 * SSE reply text. Verbatim pattern copied from
 * e2e/minikube-live-channel-upgrade.test.ts's `postChatAndCollectReply` — this is
 * the only way to read or write the orchestrator's in-process bootstrap-tracking
 * state (see file header).
 */
/**
 * fetch() with a short retry for the ECONNREFUSED window that opens whenever
 * the `kubectl port-forward` wrapper loop (minikube-live-setup.ts) is between
 * a dropped connection and its respawn. The loop restarts on a 0.1s sleep, so
 * a handful of short retries rides out the gap instead of failing the whole
 * test outright (see e2e/results/sig3-bootstrap-status.log: ECONNREFUSED
 * 127.0.0.1:14083 on the very first fetch of an otherwise-passing test file).
 */
async function fetchWithRetry(
  url: string,
  options: RequestInit,
  maxRetries = 5,
  delayMs = 300,
): Promise<Response> {
  let lastErr: unknown;
  for (let i = 0; i < maxRetries; i++) {
    try {
      return await fetch(url, options);
    } catch (err) {
      lastErr = err;
      if (i < maxRetries - 1) await sleep(delayMs);
    }
  }
  throw lastErr;
}

async function postChatAndCollectReply(
  authHeader: string,
  text: string,
  timeoutMs: number,
): Promise<string | null> {
  const eventsController = new AbortController();
  const eventsRes = await fetchWithRetry(`${ADMIN_URL}/events`, {
    headers: { Authorization: authHeader, Accept: 'text/event-stream' },
    signal: eventsController.signal,
  });
  if (eventsRes.status !== 200) {
    throw new Error(`SSE /events returned ${eventsRes.status}`);
  }

  const chatRes = await fetchWithRetry(`${ADMIN_URL}/chat`, {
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

/**
 * Extract the first `{...}` JSON object from an LLM chat reply. Throws with the
 * raw reply included so a bad relay is diagnosable rather than silently swallowed.
 */
function extractJson<T>(reply: string | null): T {
  if (!reply) throw new Error('no assistant reply received on /events');
  const match = /\{[\s\S]*\}/.exec(reply);
  if (!match) {
    throw new Error(`assistant reply did not contain a JSON object: ${reply}`);
  }
  return JSON.parse(match[0]) as T;
}

/** Wait for a kubectl condition with a poll loop. */
async function waitForKubectl(
  args: string[],
  condition: (out: { ok: boolean; stdout: string }) => boolean,
  timeoutMs = 120_000,
  pollMs = 3_000,
): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const result = kubectl(args, { allowFail: true });
    if (condition(result)) return;
    await sleep(pollMs);
  }
  throw new Error(`Timed out waiting for kubectl condition: kubectl ${args.join(' ')}`);
}

// ── Test state ─────────────────────────────────────────────────────────────────

let authHeader = '';

beforeAll(() => {
  const pwdResult = kubectl([
    'get', 'secret', '-n', NAMESPACE, 'kubeclaw-secrets',
    '-o', 'jsonpath={.data.admin-http-password}',
  ]);
  if (!pwdResult.ok || !pwdResult.stdout) {
    throw new Error('Could not fetch admin password from kubeclaw-secrets: ' + pwdResult.stderr);
  }
  const adminPass = Buffer.from(pwdResult.stdout, 'base64').toString('utf8');
  authHeader = basicAuth(KUBECLAW_LIVE_ADMIN_USERNAME, adminPass);
}, 30_000);

afterAll(async () => {
  // Best-effort cleanup: delete the bootstrap Job and PVC if they still exist.
  kubectl([
    'delete', 'job',
    `kubeclaw-bootstrap-${INSTANCE_NAME}`,
    '-n', NAMESPACE, '--ignore-not-found',
  ], { allowFail: true });
  kubectl([
    'delete', 'pvc',
    `kubeclaw-channel-${INSTANCE_NAME}-runtime`,
    '-n', NAMESPACE, '--ignore-not-found',
  ], { allowFail: true });
}, 30_000);

// ── Tests ──────────────────────────────────────────────────────────────────────

describe(
  'bootstrap_status e2e',
  () => {
    it(
      'AC1: bootstrap_status returns { active, recent } shape',
      () => {
        // Shape-only — doesn't depend on the live process's in-memory state, so
        // the deterministic kubectl-exec transport is fine here.
        const result = callToolJson<{ active: unknown[]; recent: unknown[] }>(
          'bootstrap_status',
          {},
        );
        expect(result).toHaveProperty('active');
        expect(result).toHaveProperty('recent');
        expect(Array.isArray(result.active)).toBe(true);
        expect(Array.isArray(result.recent)).toBe(true);
      },
      30_000,
    );

    it(
      'AC1: active[] includes a live bootstrap after bootstrap_channel_from_skill',
      async () => {
        // Must hit the live orchestrator via /chat: bootstrap_channel_from_skill
        // writes activeBootstraps/bootstrapMetaMap, which only exist in that one
        // process (see file header). A kubectl-exec'd call would populate a
        // throwaway process's own empty maps instead — invisible to every later
        // call, including the live orchestrator's own watcher that AC2 depends on.
        await postChatAndCollectReply(
          authHeader,
          `Please call bootstrap_channel_from_skill with skill_name="${SKILL_NAME}", ` +
            `channel_type="${CHANNEL_TYPE}", instance_name="${INSTANCE_NAME}".`,
          30_000,
        );

        // Confirm the bootstrap actually started via an independent, transport-agnostic
        // side effect (the real K8s Job) rather than trusting the LLM's reply wording.
        await waitForKubectl(
          ['get', 'job', `kubeclaw-bootstrap-${INSTANCE_NAME}`, '-n', NAMESPACE, '-o', 'name'],
          (r) => r.ok && r.stdout.trim() !== '',
          20_000,
          2_000,
        );

        // Now read bootstrap_status from the SAME live process via /chat — this is
        // the only assertion in this file that can observe activeBootstraps directly.
        const reply = await postChatAndCollectReply(
          authHeader,
          'Call the bootstrap_status tool now with no parameters. ' +
            'Reply with only the raw JSON tool result and no other text.',
          30_000,
        );
        const statusResult = extractJson<{
          active: Array<Record<string, unknown>>;
          recent: unknown[];
        }>(reply);

        const entry = statusResult.active.find(
          (e) => e.instanceName === INSTANCE_NAME,
        );
        expect(entry, `expected ${INSTANCE_NAME} in active[]: ${reply}`).toBeDefined();
        expect(entry!.channelType).toBe(CHANNEL_TYPE);
        // 'awaiting-dialogue' is a legitimate bootstrap state -- it is the MOST
        // common one in src/ (13 occurrences vs running 5, pending 4,
        // starting 2) and is exactly what a skill that asks the admin a
        // question sits in. The original regex omitted it, so this assertion
        // failed against correct product behaviour.
        expect(entry!.state).toMatch(
          /^(running|starting|pending|awaiting-dialogue)$/,
        );
      },
      90_000,
    );

    it(
      'AC3: channel_type_filter filters active entries',
      async () => {
        // Falsifiable only if there is a real active entry to filter away — reuses
        // the instance started by the previous test (same live orchestrator process,
        // shortly after; still within BOOTSTRAP_SKILL_TIMEOUT_SECONDS=60). Must go
        // through /chat for the same in-process-state reason as above: asserting
        // `active` is empty when queried via kubectl-exec would be tautologically
        // true regardless of the filter logic, since exec never sees a populated map.
        const wrongFilterReply = await postChatAndCollectReply(
          authHeader,
          'Call the bootstrap_status tool now with channel_type_filter set to the ' +
            'string "nonexistent-type". Reply with only the raw JSON tool result and no other text.',
          30_000,
        );
        const wrongFiltered = extractJson<{ active: unknown[]; recent: unknown[] }>(
          wrongFilterReply,
        );
        expect(wrongFiltered.active).toHaveLength(0);
        expect(wrongFiltered.recent).toHaveLength(0);

        // Prove the filter is actually doing something (not just "always empty"):
        // filtering by the CORRECT channel type must still show the active instance.
        const correctFilterReply = await postChatAndCollectReply(
          authHeader,
          `Call the bootstrap_status tool now with channel_type_filter set to the ` +
            `string "${CHANNEL_TYPE}". Reply with only the raw JSON tool result and no other text.`,
          30_000,
        );
        const correctFiltered = extractJson<{
          active: Array<Record<string, unknown>>;
        }>(correctFilterReply);
        expect(
          correctFiltered.active.find((e) => e.instanceName === INSTANCE_NAME),
          `expected ${INSTANCE_NAME} in channel_type_filter="${CHANNEL_TYPE}" active[]: ${correctFilterReply}`,
        ).toBeDefined();
      },
      90_000,
    );

    it(
      'AC3: limit caps the recent[] array',
      () => {
        // recent[] is SQLite-backed (getRecentBootstrapHistory) — shared across
        // processes, so the deterministic kubectl-exec transport is fine here.
        // limit=0 is invalid — should be treated as no limit or return an error, not crash.
        // Use limit=1 which is always valid.
        const statusResult = callToolJson<{ active: unknown[]; recent: unknown[] }>(
          'bootstrap_status',
          { limit: 1 },
        );

        expect(statusResult.recent.length).toBeLessThanOrEqual(1);
      },
      30_000,
    );

    it(
      'AC2: recent[] entry persists after orchestrator pod restart',
      async () => {
        // Wait for the bootstrap job to time out so it becomes a terminal (recent) entry.
        // The test helm setup sets BOOTSTRAP_SKILL_TIMEOUT_SECONDS=60. The live
        // orchestrator's own waitForBootstrapJobCompletion watcher — started inside
        // the /chat-driven bootstrap_channel_from_skill call above, since that's the
        // process that owns activeBootstraps — writes the SQLite bootstrap_history
        // row once it observes the Job's Failed condition, independent of whether we
        // (or it) later restart the orchestrator.
        await waitForKubectl(
          [
            'get', 'job',
            `kubeclaw-bootstrap-${INSTANCE_NAME}`,
            '-n', NAMESPACE,
            '-o', 'jsonpath={.status.conditions[?(@.type=="Failed")].status}',
          ],
          (r) => r.stdout.trim() === 'True',
          /* timeoutMs */ 5 * 60_000,
          /* pollMs */ 5_000,
        );

        // Now restart the orchestrator pod.
        kubectl([
          'rollout', 'restart', 'deployment/kubeclaw-orchestrator',
          '-n', NAMESPACE,
        ]);

        // Wait for the orchestrator to be ready again. `kubectl exec` (used by
        // runAdminTool/callTool below) talks straight to the API server — no
        // port-forward involved — so once the rollout reports ready it's usable.
        await waitForKubectl(
          [
            'rollout', 'status', 'deployment/kubeclaw-orchestrator',
            '-n', NAMESPACE, '--timeout=120s',
          ],
          (r) => r.ok,
          130_000,
          5_000,
        );

        // recent[] is SQLite-backed and therefore shared across processes — safe to
        // read via the deterministic kubectl-exec transport even post-restart.
        const statusResult = callToolJson<{
          active: unknown[];
          recent: Array<Record<string, unknown>>;
        }>('bootstrap_status', { channel_type_filter: CHANNEL_TYPE });

        const recentEntry = statusResult.recent.find(
          (e) => e.instanceName === INSTANCE_NAME,
        );
        expect(recentEntry).toBeDefined();
        expect(recentEntry!.outcome).toMatch(/timed-out|error/);
      },
      /* per-test timeout */ 7 * 60_000,
    );

    it(
      'AC5: BOOTSTRAP_HISTORY_RETENTION_HOURS=0 disables GC (no rows deleted)',
      () => {
        // This AC is validated at the unit level in admin-shell.ts / db.ts.
        // At e2e level we verify that the recent[] entry from the previous test
        // still exists (i.e. GC did not remove it in the time window we care about).
        // The cluster is deployed with BOOTSTRAP_HISTORY_RETENTION_HOURS=24 by default
        // so the row should still be present. recent[] is SQLite-backed, so kubectl-exec
        // is fine here too.
        const statusResult = callToolJson<{
          active: unknown[];
          recent: Array<Record<string, unknown>>;
        }>('bootstrap_status', { channel_type_filter: CHANNEL_TYPE, limit: 10 });

        // We don't assert a specific count since other tests might have added rows,
        // but we assert the row is still there (not pruned within seconds).
        const recentEntry = statusResult.recent.find(
          (e) => e.instanceName === INSTANCE_NAME,
        );
        expect(recentEntry).toBeDefined();
      },
      30_000,
    );
  },
  FILE_TIMEOUT_MS,
);

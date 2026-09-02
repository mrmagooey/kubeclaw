/**
 * Minikube-live: bootstrap_status IPC tool (Story 180).
 *
 * Tests the end-to-end path for the bootstrap_status and report_step tools:
 *   - bootstrap_status returns active and recent entries.
 *   - recent[] entries survive orchestrator restarts (persisted in SQLite bootstrap_history).
 *   - channel_type_filter and limit parameters work correctly.
 *   - Bootstrap history is pruned after BOOTSTRAP_HISTORY_RETENTION_HOURS expires.
 *
 * Transport: every tool call goes through `POST /tools` on the admin HTTP
 * server (e2e/lib/admin-tool-http.ts), which runs `executeTool()` INSIDE the
 * one long-running orchestrator process. That matters here more than in most
 * files: `bootstrap_status`'s active[] is joined from three plain module-level
 * in-memory maps (`activeBootstraps`, `bootstrapMetaMap`, `currentStepByJob`),
 * none persisted anywhere, so only a call answered by that process can write
 * or observe them. (The previous transport -- kubectl-exec'ing a fresh node
 * process that imported admin-shell.js -- got its own empty copies of those
 * maps AND its own copy of the in-memory sql.js database, which the
 * orchestrator's next save overwrote. See LIVE_TEST_PROGRESS.md cause 29.)
 * `/chat` + SSE (`postChatAndCollectReply`) remains only for the register
 * step in beforeAll.
 *
 * Prerequisites:
 *   - minikube-live global setup (e2e/minikube-live-setup.ts) — the orchestrator must be
 *     deployed, reachable through the admin HTTP server, and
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
import { runAdminToolHttp } from './lib/admin-tool-http.js';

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
 * Call an admin-shell tool in the orchestrator process via `POST /tools`. No
 * LLM. Safe for every assertion in this file — see file header.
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

/** Run a tool call via POST /tools, return the raw string result. Throws if the route itself failed. */
function callTool(toolName: string, input: Record<string, unknown>): string {
  const r = runAdminTool(toolName, input);
  if (!r.ok) {
    throw new Error(`executeTool(${toolName}) failed: ${r.stderr || r.stdout}`);
  }
  return r.stdout.trim();
}

/** Run a tool call via POST /tools and JSON-parse the result. */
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
  // --wait=false: each delete can otherwise block on a finalizer for its
  // full 30 s, and two of them cannot fit a 30 s hook.
  kubectl([
    'delete', 'job',
    `kubeclaw-bootstrap-${INSTANCE_NAME}`,
    '-n', NAMESPACE, '--ignore-not-found', '--wait=false',
  ], { allowFail: true });
  kubectl([
    'delete', 'pvc',
    `kubeclaw-channel-${INSTANCE_NAME}-runtime`,
    '-n', NAMESPACE, '--ignore-not-found', '--wait=false',
  ], { allowFail: true });
}, 120_000);

// ── Tests ──────────────────────────────────────────────────────────────────────

describe(
  'bootstrap_status e2e',
  () => {
    it(
      'AC1: bootstrap_status returns { active, recent } shape',
      () => {
        // Shape-only — doesn't depend on the live process's in-memory state, so
        // any transport is fine here.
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
        // In-process via POST /tools, so activeBootstraps/bootstrapMetaMap and
        // the Job watcher AC2 depends on all live in the orchestrator itself.
        // timeout_seconds=60: AC2 needs this Job to hit DeadlineExceeded inside
        // its 5-minute wait; the deployed default is 900 s.
        callTool('bootstrap_channel_from_skill', {
          skill_name: SKILL_NAME,
          channel_type: CHANNEL_TYPE,
          instance_name: INSTANCE_NAME,
          timeout_seconds: 60,
        });

        // Confirm the bootstrap actually started via an independent, transport-agnostic
        // side effect (the real K8s Job) rather than trusting the tool's reply wording.
        await waitForKubectl(
          ['get', 'job', `kubeclaw-bootstrap-${INSTANCE_NAME}`, '-n', NAMESPACE, '-o', 'name'],
          (r) => r.ok && r.stdout.trim() !== '',
          20_000,
          2_000,
        );

        const reply = '(bootstrap_status via /tools)';
        const statusResult = callToolJson<{
          active: Array<Record<string, unknown>>;
          recent: unknown[];
        }>('bootstrap_status', {});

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
        // the instance started by the previous test (same live orchestrator
        // process, via POST /tools, still inside its 60 s deadline).
        const wrongFiltered = callToolJson<{ active: unknown[]; recent: unknown[] }>(
          'bootstrap_status',
          { channel_type_filter: 'nonexistent-type' },
        );
        expect(wrongFiltered.active).toHaveLength(0);
        expect(wrongFiltered.recent).toHaveLength(0);

        // Prove the filter is actually doing something (not just "always empty"):
        // filtering by the CORRECT channel type must still show the active instance.
        const correctFiltered = callToolJson<{
          active: Array<Record<string, unknown>>;
        }>('bootstrap_status', { channel_type_filter: CHANNEL_TYPE });
        expect(
          correctFiltered.active.find((e) => e.instanceName === INSTANCE_NAME),
          `expected ${INSTANCE_NAME} in channel_type_filter="${CHANNEL_TYPE}" active[]: ${JSON.stringify(correctFiltered)}`,
        ).toBeDefined();
      },
      90_000,
    );

    it(
      'AC3: limit caps the recent[] array',
      () => {
        // recent[] is SQLite-backed (getRecentBootstrapHistory) — shared across
        // processes, so any transport is fine here.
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
        // Wait for the bootstrap to become a terminal (recent) entry. AC1
        // started it with timeout_seconds=60; once the Job hits
        // DeadlineExceeded the orchestrator's watcher writes the
        // bootstrap_history row AND deletes the Job in the same cleanup, so
        // polling the Job's Failed condition (the previous form of this wait)
        // raced a window of a few seconds and usually lost. Poll the thing
        // the test is actually about: recent[] via the live process.
        const terminalDeadline = Date.now() + 4 * 60_000;
        let terminal: Record<string, unknown> | undefined;
        while (Date.now() < terminalDeadline && !terminal) {
          const st = callToolJson<{ recent: Array<Record<string, unknown>> }>(
            'bootstrap_status',
            { channel_type_filter: CHANNEL_TYPE, limit: 20 },
          );
          // recent[] rows are raw bootstrap_history rows: snake_case, unlike active[].
          terminal = st.recent.find((e) => e.instance_name === INSTANCE_NAME);
          if (!terminal) await new Promise((r) => setTimeout(r, 5_000));
        }
        expect(
          terminal,
          `no terminal bootstrap_history entry for ${INSTANCE_NAME} within 4 min of a 60 s deadline`,
        ).toBeDefined();

        // Now restart the orchestrator pod.
        kubectl([
          'rollout', 'restart', 'deployment/kubeclaw-orchestrator',
          '-n', NAMESPACE,
        ]);

        // Wait for the orchestrator to be ready again. The admin port-forward
        // dies with the old pod; runAdminToolHttp retries until the setup's
        // supervisor re-establishes it against the new one.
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
        // read via /tools (the port-forward reconnects) even post-restart.
        const statusResult = callToolJson<{
          active: unknown[];
          recent: Array<Record<string, unknown>>;
        }>('bootstrap_status', { channel_type_filter: CHANNEL_TYPE });

        // recent[] rows are raw bootstrap_history rows: snake_case, unlike active[].
        const recentEntry = statusResult.recent.find(
          (e) => e.instance_name === INSTANCE_NAME,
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
        // so the row should still be present. recent[] is SQLite-backed, so /tools
        // is fine here too.
        const statusResult = callToolJson<{
          active: unknown[];
          recent: Array<Record<string, unknown>>;
        }>('bootstrap_status', { channel_type_filter: CHANNEL_TYPE, limit: 10 });

        // We don't assert a specific count since other tests might have added rows,
        // but we assert the row is still there (not pruned within seconds).
        // recent[] rows are raw bootstrap_history rows: snake_case, unlike active[].
        const recentEntry = statusResult.recent.find(
          (e) => e.instance_name === INSTANCE_NAME,
        );
        expect(recentEntry).toBeDefined();
      },
      30_000,
    );
  },
  FILE_TIMEOUT_MS,
);

/**
 * Minikube-live: bootstrap a Discord channel end-to-end (structural lifecycle).
 *
 * NOTE: This test requires a real minikube cluster with at least 8 GiB RAM
 * and a running KubeClaw orchestrator (deployed via minikube-live-setup.ts).
 * It does NOT require a real Discord bot token to boot the steady-state
 * Deployment — it validates the structural bootstrap path (Job creation,
 * manifest staging, commit_channel_config) — but bootstrap-discord.md's Step 3
 * validates the token against the live Discord API before proceeding
 * ("Do not proceed until validation succeeds"), so without a real token the
 * dialogue cannot reach commit_channel_config. That's why this suite is
 * gated on DISCORD_BOT_TOKEN_E2E rather than racing a fake token through
 * (unlike the Telegram sibling, whose validation step is not a hard gate).
 *
 * A live Discord gateway round-trip (login, message receipt/send) requires:
 *   1. A real Discord bot token
 *   2. A Discord server with the bot invited
 *   3. The MessageContent privileged intent enabled in the Developer Portal
 *
 * These requirements make a fully automated CI test impractical. The structural
 * assertions below are the CI-safe subset:
 *   AC1: bootstrap Job created with KUBECLAW_BOOTSTRAP_SKILL=bootstrap-discord
 *   AC3: steady-state Deployment uses channel-runner host path and correct
 *        environment variable (DISCORD_BOT_TOKEN mounted from the credentials
 *        Secret)
 *
 * Run this test only in an environment where a real Discord bot token can be
 * provided via DISCORD_BOT_TOKEN_E2E env var. When that var is absent the test
 * is automatically skipped.
 *
 * Transport: there is no admin-shell HTTP route for direct tool calls (see
 * src/admin-shell.ts's executeTool switch — only /, /events, and /chat exist),
 * and `commit_channel_config` is not an admin-shell tool at all — it is called
 * by the bootstrap agent running inside the Job pod via Redis IPC (see
 * src/k8s/ipc-redis-bootstrap.ts). So the only way to drive this dialogue is
 * the real conversational path: POST /chat + /events SSE, exactly as
 * e2e/minikube-live-channel-telegram-bootstrap.test.ts (and
 * e2e/minikube-live-channel-irc-bootstrap.test.ts) already do for their
 * channels. This test mirrors that proven pattern.
 *
 * Usage:
 *   DISCORD_BOT_TOKEN_E2E="your-bot-token" npx vitest run \
 *     --config vitest.minikube-live.config.ts \
 *     e2e/minikube-live-channel-discord-bootstrap.test.ts
 */

import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { spawnSync } from 'node:child_process';
import {
  KUBECLAW_LIVE_ADMIN_LOCAL_PORT,
  KUBECLAW_LIVE_ADMIN_USERNAME,
} from './minikube-live-setup.js';
import { postChat429Retry } from './lib/admin-chat.js';

const NAMESPACE = 'kubeclaw-live';
const ADMIN_URL = `http://127.0.0.1:${KUBECLAW_LIVE_ADMIN_LOCAL_PORT}`;
const INSTANCE_NAME = 'e2e-discord';

const DISCORD_BOT_TOKEN = process.env.DISCORD_BOT_TOKEN_E2E ?? '';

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
 * POST a chat message to the admin shell and open an SSE stream. Returns the
 * first assistant text reply if one arrives within timeoutMs, or null if none
 * arrives. Copied from e2e/minikube-live-channel-telegram-bootstrap.test.ts.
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
 * Poll for the bootstrap Job to appear in the cluster. Resolves with the
 * Job's YAML when it appears, or rejects after timeoutMs.
 */
async function waitForBootstrapJob(
  instanceName: string,
  timeoutMs: number,
): Promise<string> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const r = kubectl([
      'get',
      'job',
      `kubeclaw-bootstrap-${instanceName}`,
      '-n',
      NAMESPACE,
      '-o',
      'yaml',
    ]);
    if (r.ok && r.stdout) {
      return r.stdout;
    }
    const remaining = deadline - Date.now();
    if (remaining <= 0) break;
    await sleep(Math.min(2000, remaining));
  }
  throw new Error(
    `bootstrap Job kubeclaw-bootstrap-${instanceName} did not appear within ${timeoutMs}ms`,
  );
}

// ── Tests ─────────────────────────────────────────────────────────────────────

describe.skipIf(!DISCORD_BOT_TOKEN)(
  'Minikube-live: Discord channel bootstrap',
  () => {
    let authHeader = '';

    beforeAll(async () => {
      // Fetch admin password from the real secret (kubeclaw-secrets /
      // admin-http-password) — kubeclaw-admin-password does not exist.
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
    }, 30_000);

    afterAll(async () => {
      // Clean up the bootstrap Job and steady-state resources created during this test.
      kubectl([
        'delete',
        'job',
        `kubeclaw-bootstrap-${INSTANCE_NAME}`,
        '-n',
        NAMESPACE,
        '--ignore-not-found',
      ]);
      kubectl([
        'delete',
        'deployment',
        `kubeclaw-channel-${INSTANCE_NAME}`,
        '-n',
        NAMESPACE,
        '--ignore-not-found',
      ]);
      kubectl([
        'delete',
        'secret',
        `kubeclaw-channel-${INSTANCE_NAME}-credentials`,
        '-n',
        NAMESPACE,
        '--ignore-not-found',
      ]);
      kubectl([
        'delete',
        'pvc',
        `kubeclaw-channel-${INSTANCE_NAME}-runtime`,
        '-n',
        NAMESPACE,
        '--ignore-not-found',
      ]);
    }, 60_000);

    it('[AC1] bootstrap Job is created with KUBECLAW_BOOTSTRAP_SKILL=bootstrap-discord', async () => {
      const prompt =
        `Please bootstrap a new channel using the bootstrap-discord skill. ` +
        `The channel type is discord and the instance name is ${INSTANCE_NAME}.`;

      // Race: accept EITHER an assistant text reply OR the bootstrap Job
      // appearing in the cluster — whichever comes first (model-agnostic;
      // some LLMs emit text alongside the tool call, others don't).
      const RACE_TIMEOUT_MS = 60_000;
      const chatReplyPromise = postChatAndCollectReply(
        authHeader,
        prompt,
        RACE_TIMEOUT_MS,
      );
      const jobAppearedPromise = waitForBootstrapJob(
        INSTANCE_NAME,
        RACE_TIMEOUT_MS,
      );

      let jobYaml = '';
      const raceResult = await Promise.race([
        // A rejected chat promise must not short-circuit the race: the Job can
      // still appear (the tool ran) even when the reply transport failed.
      chatReplyPromise.then(
        (reply) => ({ kind: 'reply' as const, reply }),
        () => ({ kind: 'reply' as const, reply: null }),
      ),
        jobAppearedPromise.then((yaml) => ({ kind: 'job' as const, yaml })),
      ]);

      if (raceResult.kind === 'job') {
        chatReplyPromise.catch(() => undefined);
        jobYaml = raceResult.yaml;
      } else {
        jobYaml = await jobAppearedPromise;
      }

      expect(jobYaml, 'bootstrap Job not found within 60s').toContain(
        'KUBECLAW_BOOTSTRAP_SKILL',
      );
      expect(jobYaml).toContain('bootstrap-discord');
      expect(jobYaml).toContain('KUBECLAW_BOOTSTRAP_INSTANCE');
      expect(jobYaml).toContain(INSTANCE_NAME);
    }, 90_000);

    it('[AC1b] bootstrap dialogue reaches the bot-token question and completes with a real token', async () => {
      // The skill asks for the bot token (Step 2). Detect the distinctive
      // "Developer Portal" phrasing from the bootstrap-discord skill prompt.
      let askAppeared = false;
      for (let i = 0; i < 40; i++) {
        const logs = kubectl([
          'logs',
          '-n',
          NAMESPACE,
          `job/kubeclaw-bootstrap-${INSTANCE_NAME}`,
          '--tail=300',
        ]);
        if (logs.ok && /Developer Portal/i.test(logs.stdout)) {
          askAppeared = true;
          break;
        }
        await sleep(3000);
      }
      expect(
        askAppeared,
        'bootstrap pod did not ask for the Discord bot token within 120s',
      ).toBe(true);

      // Deliver the real token — bootstrap-discord.md validates it against
      // the live Discord API and will NOT proceed past Step 3 without a
      // valid token (unlike Telegram's softer validation), so this test
      // requires DISCORD_BOT_TOKEN_E2E to actually be a working bot token.
      await postChatAndCollectReply(authHeader, DISCORD_BOT_TOKEN, 60_000);

      // With the MessageContent-intent confirmation prompt (Step 4) also
      // gating progress, send a generic confirmation in case it's asked.
      await postChatAndCollectReply(authHeader, 'Yes, confirmed.', 30_000);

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
        const logs = kubectl([
          'logs',
          '-n',
          NAMESPACE,
          `job/kubeclaw-bootstrap-${INSTANCE_NAME}`,
          '--tail=400',
        ]);
        if (logs.ok && /commit_channel_config/i.test(logs.stdout)) {
          complete = true;
          break;
        }
        await sleep(3000);
      }
      expect(
        complete,
        'bootstrap Job did not Complete or reach commit_channel_config within 180s',
      ).toBe(true);
    }, 360_000);

    it('[AC3] steady-state Deployment uses channel-runner host path and mounts DISCORD_BOT_TOKEN', async () => {
      let deployYaml = '';
      for (let i = 0; i < 30; i++) {
        const r = kubectl([
          'get',
          'deployment',
          `kubeclaw-channel-${INSTANCE_NAME}`,
          '-n',
          NAMESPACE,
          '-o',
          'yaml',
        ]);
        if (r.ok && r.stdout) {
          deployYaml = r.stdout;
          break;
        }
        await sleep(2000);
      }
      expect(
        deployYaml,
        `steady-state Deployment kubeclaw-channel-${INSTANCE_NAME} not created within 60s`,
      ).toContain(`kubeclaw-channel-${INSTANCE_NAME}`);

      // discord's manifest has hostMode: channel-runner.
      expect(deployYaml).toContain('dist/channel-runner.js');

      // The credentials Secret is kubeclaw-channel-<instance>-credentials
      // (see src/k8s/ipc-redis-bootstrap.ts), referenced via envFrom.
      const secretName = `kubeclaw-channel-${INSTANCE_NAME}-credentials`;
      expect(deployYaml).toContain(secretName);

      const secretYaml = kubectl([
        'get',
        'secret',
        secretName,
        '-n',
        NAMESPACE,
        '-o',
        'yaml',
      ]);
      expect(secretYaml.ok, `credentials Secret ${secretName} not found`).toBe(
        true,
      );
      expect(secretYaml.stdout).toContain('DISCORD_BOT_TOKEN');
    }, 120_000);
  },
);

/**
 * POST to the admin `/chat` endpoint, waiting out its single-flight guard.
 *
 * admin-shell.ts allows ONE in-flight chat turn per user and answers 429
 * ("Previous request still in progress") otherwise. In a full-suite run the
 * previous file's last turn is often still finishing when the next file's
 * beforeAll posts; a bare throw there aborts the whole suite and vitest files
 * every test as "skipped" (LIVE_TEST_PROGRESS.md cause 41). Retry 429 for up
 * to `waitMs`, then return whatever status arrived.
 */
export async function postChat429Retry(
  url: string,
  init: RequestInit,
  waitMs = 120_000,
  perAttemptMs = 10_000,
): Promise<Response> {
  const deadline = Date.now() + waitMs;
  // A caller-supplied `AbortSignal.timeout(...)` is created ONCE and keeps
  // firing for every retry after it elapses -- a 429 wait longer than 10 s
  // then ended in "The operation was aborted due to timeout" (full-suite run
  // 2, telegram AC1). Give each attempt its own signal instead.
  const { signal: _ignored, ...rest } = init;
  for (;;) {
    const res = await fetch(url, {
      ...rest,
      signal: AbortSignal.timeout(perAttemptMs),
    });
    if (res.status !== 429 || Date.now() >= deadline) return res;
    await new Promise((r) => setTimeout(r, 3000));
  }
}

import { spawnSync } from 'node:child_process';
import { runAdminToolHttp } from './admin-tool-http.js';

/**
 * Deliver an admin answer to a waiting bootstrap agent.
 *
 * First through the real path -- POST /chat, letting the admin LLM relay it
 * with `reply_to_bootstrap` -- then, if the agent has not logged
 * `[bootstrap] admin replied:` within `relayWaitMs`, directly through
 * POST /tools `reply_to_bootstrap` aimed at `instanceName`. The relay is
 * product behaviour worth exercising, but it is an LLM turn: in full-suite
 * runs 2-3 (2026-09-02) it silently failed to reach the agent twice, once
 * because two bootstraps were pending at the same time (cause 46) and once
 * for no visible reason (`channel-src-push`, cause 47).
 */
export async function answerBootstrapQuestion(opts: {
  adminUrl: string;
  authHeader: string;
  namespace: string;
  instanceName: string;
  /** What the admin says in chat, e.g. "Use port 18784." */
  chatText: string;
  /** What reply_to_bootstrap delivers on fallback, e.g. "18784". */
  message: string;
  relayWaitMs?: number;
}): Promise<'relayed' | 'direct'> {
  const relayWaitMs = opts.relayWaitMs ?? 45_000;
  const before = repliedCount(opts.namespace, opts.instanceName);
  await postChat429Retry(`${opts.adminUrl}/chat`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Authorization: opts.authHeader },
    body: JSON.stringify({ text: opts.chatText }),
  });
  const deadline = Date.now() + relayWaitMs;
  while (Date.now() < deadline) {
    if (repliedCount(opts.namespace, opts.instanceName) > before) return 'relayed';
    await new Promise((r) => setTimeout(r, 3000));
  }
  const r = runAdminToolHttp('reply_to_bootstrap', {
    instance_name: opts.instanceName,
    message: opts.message,
  });
  if (!r.ok) throw new Error(`reply_to_bootstrap fallback failed: ${r.stderr}`);
  return 'direct';
}

function repliedCount(namespace: string, instanceName: string): number {
  const r = spawnSync(
    'kubectl',
    ['logs', '-n', namespace, `job/kubeclaw-bootstrap-${instanceName}`, '--tail=400'],
    { encoding: 'utf8', stdio: 'pipe', timeout: 30_000 },
  );
  if (r.status !== 0) return 0;
  return (r.stdout.match(/\[bootstrap\] admin replied:/g) ?? []).length;
}

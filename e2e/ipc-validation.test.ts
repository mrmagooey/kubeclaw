/**
 * e2e: orchestrator validates inbound channel-pod IPC streams (Task 4).
 *
 * src/k8s/ipc-redis.ts's handleTaskRequestFields() parses every inbound
 * kubeclaw:task-requests field bag through src/ipc/validate.ts's
 * parseTaskRequest() before doing anything else. A malformed message (here:
 * an unknown `type`) must not be silently dropped — the orchestrator replies
 * {ok:false, error:"invalid_request: ..."} on the caller-supplied
 * resultStream, so a channel pod's blocking IPC read fails fast instead of
 * hitting its own timeout.
 *
 * Runs against the shared cluster/orchestrator brought up by global-setup.ts.
 * No helm install of its own and no shared-state mutation beyond an XADD on
 * the global kubeclaw:task-requests stream (the same pattern every other
 * task-request IPC e2e test uses) — belongs in the parallel phase.
 *
 * Run:
 *   npx vitest run --config vitest.e2e.config.ts e2e/ipc-validation.test.ts
 */
import { describe, it, expect } from 'vitest';
import {
  getSharedRedis,
  redisConfigured,
  isKubeclawDeployed,
} from './setup.js';

/** Flatten a Redis stream entry's alternating [field, value, ...] array into pairs. */
function pairs(a: string[]): [string, string][] {
  const o: [string, string][] = [];
  for (let i = 0; i < a.length; i += 2) o.push([a[i], a[i + 1]]);
  return o;
}

describe.skipIf(!redisConfigured())(
  'orchestrator rejects malformed channel IPC',
  () => {
    it('replies ok:false on the result stream for an unknown task type', async (ctx) => {
      if (!isKubeclawDeployed()) return ctx.skip();
      const redis = getSharedRedis();
      if (!redis) return ctx.skip();

      const resultStream = `kubeclaw:secret-result:${Date.now()}-e2e`;
      await redis.xadd(
        'kubeclaw:task-requests',
        '*',
        'type',
        'drop_tables',
        'resultStream',
        resultStream,
      );

      const res = await redis.xread(
        'BLOCK',
        10_000,
        'STREAMS',
        resultStream,
        '0',
      );
      expect(res).not.toBeNull();
      const [[, messages]] = res as [string, [string, string[]][]][];
      const fields = Object.fromEntries(pairs(messages[0][1]));
      expect(JSON.parse(fields.result)).toMatchObject({
        ok: false,
        error: expect.stringContaining('invalid_request'),
      });
    }, 30_000);
  },
);

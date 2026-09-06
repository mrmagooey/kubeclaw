/**
 * Stands in for the real orchestrator for conformance/run-channel-conformance.sh.
 * XREADs kubeclaw:task-requests, validates every bag with core's own
 * kubeclaw.channel.v1 parser (the exact rules the real orchestrator applies
 * — imported directly from ../../src/ipc/validate.ts, not a vendored copy,
 * since this fixture lives inside core's own tree), and replies {ok:true}
 * on resultStream when one is given (task_run_report carries none — see
 * reportTaskRun's doc comment in the template's src/ipc/client.ts — so this
 * loop just logs acceptance for it instead of writing a reply nobody reads).
 */
import { Redis } from 'ioredis';
import {
  parseTaskRequest,
  IpcValidationError,
} from '../../src/ipc/validate.js';

const redisUrl = process.env.REDIS_URL ?? 'redis://localhost:6379';

async function main(): Promise<void> {
  const redis = new Redis(redisUrl);
  let lastId = '$';

  console.log('[fake-orchestrator] watching kubeclaw:task-requests');
  // Loop forever; run-channel-conformance.sh kills this process when done.
  for (;;) {
    const res = (await redis.xread(
      'BLOCK',
      5000,
      'STREAMS',
      'kubeclaw:task-requests',
      lastId,
    )) as [string, [string, string[]][]][] | null;
    if (!res) continue;
    for (const [, messages] of res) {
      for (const [id, flat] of messages) {
        lastId = id;
        const fields: Record<string, string> = {};
        for (let i = 0; i < flat.length; i += 2) fields[flat[i]] = flat[i + 1];
        try {
          const parsed = parseTaskRequest(fields);
          console.log('[fake-orchestrator] accepted', parsed.type);
          const resultStream = fields.resultStream;
          if (resultStream) {
            await redis.xadd(
              resultStream,
              '*',
              'result',
              JSON.stringify({ ok: true }),
            );
          }
        } catch (err) {
          const reason =
            err instanceof IpcValidationError ? err.message : String(err);
          console.error('[fake-orchestrator] REJECTED', reason);
          const resultStream = fields.resultStream;
          if (resultStream) {
            await redis.xadd(
              resultStream,
              '*',
              'result',
              JSON.stringify({ ok: false, error: reason }),
            );
          }
        }
      }
    }
  }
}

main().catch((err) => {
  console.error('[fake-orchestrator] fatal', err);
  process.exit(1);
});

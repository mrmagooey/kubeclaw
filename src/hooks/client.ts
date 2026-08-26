import {
  parseHookResponse,
  type HookRequest,
  type HookResponse,
} from './types.js';

export interface HookTarget {
  name: string;
  endpoint: string;
  path: string;
  timeoutMs: number;
}

/**
 * POST one hook request. Never throws — every failure comes back as
 * `{ error }` for the dispatcher to resolve through the hook's failurePolicy.
 */
export async function callHook(
  target: HookTarget,
  req: HookRequest,
  budgetMs: number,
): Promise<HookResponse | { error: string }> {
  const timeout = Math.max(1, Math.min(target.timeoutMs, budgetMs));
  try {
    const res = await fetch(`${target.endpoint}${target.path}`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(req),
      signal: AbortSignal.timeout(timeout),
    });
    if (!res.ok) return { error: `hook returned HTTP ${res.status}` };
    return parseHookResponse(req.point, await res.json());
  } catch (err) {
    return { error: err instanceof Error ? err.message : String(err) };
  }
}

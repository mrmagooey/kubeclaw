/**
 * Hook chain dispatch for one tool call at one hook point.
 *
 * Hooks arrive pre-sorted (order asc, then name) from getHookEntries. Mutations
 * chain: each hook sees the previous hook's output. The first deny at tool.pre
 * short-circuits. A per-point budget bounds the whole chain; once it is spent,
 * remaining hooks resolve by their own failurePolicy without being called.
 *
 * Never throws.
 */
import { logger } from '../logger.js';
import { getHookEntries } from '../capabilities/client.js';
import type { ChannelMetrics } from '../metrics/channel.js';
import type { HookPoint } from '../capabilities/types.js';
import { callHook } from './client.js';
import {
  isHookableTool,
  HOOK_CHAIN_BUDGET_MS,
  type HookRequest,
} from './types.js';

interface CommonArgs {
  channel: string;
  group: string;
  toolName: string;
  internalToolNames: ReadonlySet<string>;
  metrics?: Pick<ChannelMetrics, 'recordHookCall'>;
  /** Injectable clock for tests. */
  now?: () => number;
}

export type PreArgs = CommonArgs & { args: Record<string, unknown> };
export type PostArgs = CommonArgs & {
  args: Record<string, unknown>;
  result: string;
  /**
   * Same cap the tool-job pod applies before it returns a result. Applied
   * here too because a tool.post `mutate` can otherwise reintroduce an
   * unbounded string after the pod-side truncation already happened.
   * Undefined means no cap was configured — skip clamping, don't invent one.
   */
  maxToolOutputBytes?: number;
};

export type PreResult =
  | { decision: 'allow'; arguments: Record<string, unknown> }
  | { decision: 'deny'; reason: string };

function applicable(a: CommonArgs, point: HookPoint) {
  let entries;
  try {
    entries = getHookEntries(a.channel, point);
  } catch (err) {
    // Enumeration failure (the capability registry / DB layer itself is
    // unavailable, or a corrupt capability row throws inside
    // getAllCapabilities' JSON.parse — a live-data risk, not just a test
    // artifact) is systemic and indistinguishable from "zero hooks
    // registered": we have no way to tell whether a deny-hook exists to
    // consult. Deliberate policy: fail OPEN here. Failing closed would deny
    // every tool call for every operator who never registered a hook the
    // moment the registry hiccups, which is worse than this narrow bypass.
    // This does NOT change behaviour for an individual *registered* hook
    // that fails at call time — that still fails CLOSED via its own
    // failurePolicy below.
    logger.error(
      { point, channel: a.channel, err },
      'hook enumeration failed; treating as zero hooks registered (fail open)',
    );
    a.metrics?.recordHookCall({
      hook: '<enumeration>',
      point,
      decision: 'error',
    });
    return [];
  }
  return entries.filter((e) =>
    isHookableTool(a.toolName, a.internalToolNames, e.kindMetadata.tools),
  );
}

export async function dispatchPreToolHooks(a: PreArgs): Promise<PreResult> {
  const hooks = applicable(a, 'tool.pre');
  if (hooks.length === 0) return { decision: 'allow', arguments: a.args };

  const clock = a.now ?? Date.now;
  const deadline = clock() + HOOK_CHAIN_BUDGET_MS;
  let args = a.args;

  for (const hook of hooks) {
    const remaining = deadline - clock();
    const req: HookRequest = {
      version: 1,
      point: 'tool.pre',
      group: a.group,
      channel: a.channel,
      tool: { name: a.toolName, arguments: args },
    };
    const res =
      remaining <= 0
        ? { error: 'hook chain budget exhausted' }
        : await callHook(
            {
              name: hook.name,
              endpoint: hook.endpoint,
              path: hook.kindMetadata.path,
              timeoutMs: hook.kindMetadata.timeoutMs,
            },
            req,
            remaining,
          );

    if ('error' in res) {
      a.metrics?.recordHookCall({
        hook: hook.name,
        point: 'tool.pre',
        decision: 'error',
      });
      if (hook.kindMetadata.failurePolicy === 'ignore') {
        logger.warn(
          { hook: hook.name, tool: a.toolName, err: res.error },
          'hook failed; ignoring per failurePolicy',
        );
        continue;
      }
      const reason = `hook '${hook.name}' failed (${res.error}) and its failurePolicy is 'fail'`;
      logger.info(
        { hook: hook.name, tool: a.toolName, group: a.group, reason },
        'tool call denied by hook',
      );
      return { decision: 'deny', reason };
    }

    a.metrics?.recordHookCall({
      hook: hook.name,
      point: 'tool.pre',
      decision: res.decision,
    });
    if (res.decision === 'deny') {
      logger.info(
        {
          hook: hook.name,
          tool: a.toolName,
          group: a.group,
          reason: res.reason,
        },
        'tool call denied by hook',
      );
      return { decision: 'deny', reason: res.reason ?? 'denied by hook' };
    }
    if (res.decision === 'mutate' && res.arguments) args = res.arguments;
  }

  return { decision: 'allow', arguments: args };
}

export async function dispatchPostToolHooks(a: PostArgs): Promise<string> {
  const hooks = applicable(a, 'tool.post');
  if (hooks.length === 0) return a.result;

  const clock = a.now ?? Date.now;
  const deadline = clock() + HOOK_CHAIN_BUDGET_MS;
  let result = a.result;

  for (const hook of hooks) {
    const remaining = deadline - clock();
    const req: HookRequest = {
      version: 1,
      point: 'tool.post',
      group: a.group,
      channel: a.channel,
      tool: { name: a.toolName, arguments: a.args },
      result,
    };
    const res =
      remaining <= 0
        ? { error: 'hook chain budget exhausted' }
        : await callHook(
            {
              name: hook.name,
              endpoint: hook.endpoint,
              path: hook.kindMetadata.path,
              timeoutMs: hook.kindMetadata.timeoutMs,
            },
            req,
            remaining,
          );

    if ('error' in res) {
      a.metrics?.recordHookCall({
        hook: hook.name,
        point: 'tool.post',
        decision: 'error',
      });
      if (hook.kindMetadata.failurePolicy === 'ignore') {
        logger.warn(
          { hook: hook.name, tool: a.toolName, err: res.error },
          'post hook failed; ignoring per failurePolicy',
        );
        continue;
      }
      const reason = `hook '${hook.name}' failed (${res.error}) and its failurePolicy is 'fail'`;
      logger.info(
        { hook: hook.name, tool: a.toolName, group: a.group, reason },
        'tool result suppressed by failing hook',
      );
      // Fail-closed at tool.post means the raw result must not reach the LLM.
      return `Tool result withheld: ${reason}.`;
    }

    a.metrics?.recordHookCall({
      hook: hook.name,
      point: 'tool.post',
      decision: res.decision,
    });
    if (res.decision === 'mutate' && typeof res.result === 'string') {
      result =
        a.maxToolOutputBytes !== undefined
          ? res.result.slice(0, a.maxToolOutputBytes)
          : res.result;
    }
  }

  return result;
}

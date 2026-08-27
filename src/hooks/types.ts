/**
 * Wire contracts for admin-registered hook containers.
 *
 * A hook is a `kind: 'hook'` capability that a channel pod POSTs to at a named
 * point. See docs/superpowers/specs/2026-08-26-hook-capability-kind-design.md.
 */
import type { HookPoint } from '../capabilities/types.js';

/** Total time all hooks at one point may take for a single tool call. */
export const HOOK_CHAIN_BUDGET_MS = 10_000;

/**
 * Never sent to a hook container under any configuration: its arguments carry
 * a credential-approval token and a leak is unrecoverable.
 */
export const NEVER_HOOKABLE: ReadonlySet<string> = new Set([
  'approve_tool_credential',
]);

/**
 * Static tools that are nonetheless hooked by default because their effect is
 * execution outside the channel pod.
 *
 * ponytail: one manual exception to the "internal tools are excluded" rule.
 * Revisit here if another static tool gains an external side effect.
 */
export const ALWAYS_HOOKABLE: ReadonlySet<string> = new Set(['execute_agent']);

export interface HookRequest {
  version: 1;
  point: HookPoint;
  group: string;
  channel: string;
  /** At tool.post these are the EXECUTED arguments (post tool.pre mutation). */
  tool: { name: string; arguments: Record<string, unknown> };
  /** tool.post only. */
  result?: string;
}

export interface HookResponse {
  decision: 'allow' | 'deny' | 'mutate';
  reason?: string;
  arguments?: Record<string, unknown>;
  result?: string;
}

/**
 * Validate a hook's response for the point it was called at. Returns
 * `{ error }` for anything the dispatcher must treat as a hook failure.
 */
export function parseHookResponse(
  point: HookPoint,
  raw: unknown,
): HookResponse | { error: string } {
  if (typeof raw !== 'object' || raw === null)
    return { error: 'response is not an object' };
  const r = raw as Record<string, unknown>;
  switch (r.decision) {
    case 'allow':
      return { decision: 'allow' };
    case 'deny':
      if (point === 'tool.post') {
        return { error: "decision 'deny' is not valid at tool.post" };
      }
      return {
        decision: 'deny',
        reason:
          typeof r.reason === 'string' && r.reason
            ? r.reason
            : 'denied by hook',
      };
    case 'mutate':
      if (point === 'tool.pre') {
        if (
          typeof r.arguments !== 'object' ||
          r.arguments === null ||
          Array.isArray(r.arguments)
        ) {
          return { error: "mutate at tool.pre requires an 'arguments' object" };
        }
        return {
          decision: 'mutate',
          arguments: r.arguments as Record<string, unknown>,
        };
      }
      if (typeof r.result !== 'string') {
        return { error: "mutate at tool.post requires a 'result' string" };
      }
      return { decision: 'mutate', result: r.result };
    default:
      return { error: `unknown decision '${String(r.decision)}'` };
  }
}

/**
 * Default scope rule: hook only tools that execute outside the channel pod —
 * every name NOT in the caller's set of in-process tool names — plus the
 * ALWAYS_HOOKABLE exceptions. An explicit `tools` allowlist overrides the rule
 * in both directions. NEVER_HOOKABLE always wins.
 */
export function isHookableTool(
  toolName: string,
  internalToolNames: ReadonlySet<string>,
  tools?: string[],
): boolean {
  if (NEVER_HOOKABLE.has(toolName)) return false;
  if (tools) return tools.includes(toolName);
  return ALWAYS_HOOKABLE.has(toolName) || !internalToolNames.has(toolName);
}

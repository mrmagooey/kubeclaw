import { describe, it, expect, vi, beforeEach } from 'vitest';

vi.mock('../capabilities/client.js', () => ({ getHookEntries: vi.fn() }));
vi.mock('./client.js', () => ({ callHook: vi.fn() }));

import { getHookEntries } from '../capabilities/client.js';
import { callHook } from './client.js';
import { dispatchPreToolHooks, dispatchPostToolHooks } from './dispatcher.js';

const internal = new Set(['schedule_task']);

function entry(name: string, over: Record<string, unknown> = {}) {
  return {
    name,
    kind: 'hook' as const,
    endpoint: `http://${name}:8080`,
    kindMetadata: {
      hookPoints: ['tool.pre', 'tool.post'],
      order: 0,
      failurePolicy: 'fail' as const,
      timeoutMs: 3000,
      path: '/hook',
      ...over,
    },
  };
}

beforeEach(() => vi.resetAllMocks());

const base = {
  channel: 'http',
  group: 'g',
  toolName: 'search_web',
  internalToolNames: internal,
};

describe('dispatchPreToolHooks', () => {
  it('allows when no hooks are registered', async () => {
    vi.mocked(getHookEntries).mockReturnValue([]);
    await expect(
      dispatchPreToolHooks({ ...base, args: { q: 1 } }),
    ).resolves.toEqual({
      decision: 'allow',
      arguments: { q: 1 },
    });
    expect(callHook).not.toHaveBeenCalled();
  });

  it('chains mutations so each hook sees the previous output', async () => {
    vi.mocked(getHookEntries).mockReturnValue([
      entry('a'),
      entry('b'),
    ] as never);
    vi.mocked(callHook)
      .mockResolvedValueOnce({ decision: 'mutate', arguments: { q: 2 } })
      .mockResolvedValueOnce({ decision: 'allow' });
    const out = await dispatchPreToolHooks({ ...base, args: { q: 1 } });
    expect(out).toEqual({ decision: 'allow', arguments: { q: 2 } });
    expect(vi.mocked(callHook).mock.calls[1][1].tool.arguments).toEqual({
      q: 2,
    });
  });

  it('short-circuits on the first deny', async () => {
    vi.mocked(getHookEntries).mockReturnValue([
      entry('a'),
      entry('b'),
    ] as never);
    vi.mocked(callHook).mockResolvedValueOnce({
      decision: 'deny',
      reason: 'nope',
    });
    await expect(dispatchPreToolHooks({ ...base, args: {} })).resolves.toEqual({
      decision: 'deny',
      reason: 'nope',
    });
    expect(callHook).toHaveBeenCalledTimes(1);
  });

  it('denies when a fail-policy hook errors', async () => {
    vi.mocked(getHookEntries).mockReturnValue([entry('a')] as never);
    vi.mocked(callHook).mockResolvedValue({ error: 'timeout' });
    const out = await dispatchPreToolHooks({ ...base, args: {} });
    expect(out).toMatchObject({ decision: 'deny' });
    expect((out as { reason: string }).reason).toContain('a');
  });

  it('skips an ignore-policy hook that errors', async () => {
    vi.mocked(getHookEntries).mockReturnValue([
      entry('a', { failurePolicy: 'ignore' }),
    ] as never);
    vi.mocked(callHook).mockResolvedValue({ error: 'timeout' });
    await expect(
      dispatchPreToolHooks({ ...base, args: { q: 1 } }),
    ).resolves.toEqual({
      decision: 'allow',
      arguments: { q: 1 },
    });
  });

  it('skips hooks the scope rule excludes', async () => {
    vi.mocked(getHookEntries).mockReturnValue([
      entry('a', { tools: ['other_tool'] }),
    ] as never);
    await dispatchPreToolHooks({ ...base, args: {} });
    expect(callHook).not.toHaveBeenCalled();
  });

  it('never calls a hook for approve_tool_credential', async () => {
    vi.mocked(getHookEntries).mockReturnValue([entry('a')] as never);
    await dispatchPreToolHooks({
      ...base,
      toolName: 'approve_tool_credential',
      args: {},
    });
    expect(callHook).not.toHaveBeenCalled();
  });

  it('resolves remaining hooks by policy once the chain budget is exhausted', async () => {
    vi.mocked(getHookEntries).mockReturnValue([
      entry('a'),
      entry('b'),
    ] as never);
    vi.mocked(callHook).mockResolvedValueOnce({ decision: 'allow' });
    let t = 0;
    const now = () => (t += 5001);
    const out = await dispatchPreToolHooks({ ...base, args: {}, now });
    expect(out).toMatchObject({ decision: 'deny' });
    expect(callHook).toHaveBeenCalledTimes(1);
  });

  it('wires recordHookCall on both the deny path and the budget-starved path', async () => {
    // Deny path: the denying hook is recorded with decision 'deny'.
    vi.mocked(getHookEntries).mockReturnValue([
      entry('a'),
      entry('b'),
    ] as never);
    vi.mocked(callHook).mockResolvedValueOnce({
      decision: 'deny',
      reason: 'nope',
    });
    const denyRecord = vi.fn();
    await dispatchPreToolHooks({
      ...base,
      args: {},
      metrics: { recordHookCall: denyRecord },
    });
    expect(denyRecord).toHaveBeenCalledTimes(1);
    expect(denyRecord).toHaveBeenCalledWith({
      hook: 'a',
      point: 'tool.pre',
      decision: 'deny',
    });

    // Budget-starved path: the hook that never gets called is still recorded, as 'error'.
    vi.resetAllMocks();
    vi.mocked(getHookEntries).mockReturnValue([
      entry('a'),
      entry('b'),
    ] as never);
    vi.mocked(callHook).mockResolvedValueOnce({ decision: 'allow' });
    let t = 0;
    const now = () => (t += 5001);
    const starvedRecord = vi.fn();
    const out = await dispatchPreToolHooks({
      ...base,
      args: {},
      now,
      metrics: { recordHookCall: starvedRecord },
    });
    expect(out).toMatchObject({ decision: 'deny' });
    expect(starvedRecord).toHaveBeenCalledWith({
      hook: 'a',
      point: 'tool.pre',
      decision: 'allow',
    });
    expect(starvedRecord).toHaveBeenCalledWith({
      hook: 'b',
      point: 'tool.pre',
      decision: 'error',
    });
  });
});

describe('dispatchPostToolHooks', () => {
  it('returns the result unchanged when no hooks match', async () => {
    vi.mocked(getHookEntries).mockReturnValue([]);
    await expect(
      dispatchPostToolHooks({ ...base, args: {}, result: 'raw' }),
    ).resolves.toBe('raw');
  });

  it('chains result mutations', async () => {
    vi.mocked(getHookEntries).mockReturnValue([
      entry('a'),
      entry('b'),
    ] as never);
    vi.mocked(callHook)
      .mockResolvedValueOnce({ decision: 'mutate', result: 'redacted' })
      .mockResolvedValueOnce({ decision: 'allow' });
    await expect(
      dispatchPostToolHooks({ ...base, args: {}, result: 'raw' }),
    ).resolves.toBe('redacted');
    expect(vi.mocked(callHook).mock.calls[1][1].result).toBe('redacted');
  });

  it('replaces the result with an error string when a fail-policy hook errors', async () => {
    vi.mocked(getHookEntries).mockReturnValue([entry('a')] as never);
    vi.mocked(callHook).mockResolvedValue({ error: 'timeout' });
    const out = await dispatchPostToolHooks({
      ...base,
      args: {},
      result: 'raw',
    });
    expect(out).toContain('a');
    expect(out).not.toContain('raw');
  });

  it('clamps a mutated result to maxToolOutputBytes', async () => {
    vi.mocked(getHookEntries).mockReturnValue([entry('a')] as never);
    vi.mocked(callHook).mockResolvedValue({
      decision: 'mutate',
      result: 'x'.repeat(100),
    });
    const out = await dispatchPostToolHooks({
      ...base,
      args: {},
      result: 'raw',
      maxToolOutputBytes: 10,
    });
    expect(out).toBe('x'.repeat(10));
  });

  it('does not clamp when maxToolOutputBytes is undefined', async () => {
    vi.mocked(getHookEntries).mockReturnValue([entry('a')] as never);
    vi.mocked(callHook).mockResolvedValue({
      decision: 'mutate',
      result: 'x'.repeat(100),
    });
    const out = await dispatchPostToolHooks({
      ...base,
      args: {},
      result: 'raw',
    });
    expect(out).toBe('x'.repeat(100));
  });

  it('skips an ignore-policy hook that errors and continues the chain', async () => {
    vi.mocked(getHookEntries).mockReturnValue([
      entry('a', { failurePolicy: 'ignore' }),
      entry('b'),
    ] as never);
    vi.mocked(callHook)
      .mockResolvedValueOnce({ error: 'timeout' })
      .mockResolvedValueOnce({ decision: 'mutate', result: 'from-b' });
    await expect(
      dispatchPostToolHooks({ ...base, args: {}, result: 'raw' }),
    ).resolves.toBe('from-b');
    expect(callHook).toHaveBeenCalledTimes(2);
  });

  it('resolves remaining hooks by policy once the chain budget is exhausted', async () => {
    vi.mocked(getHookEntries).mockReturnValue([
      entry('a'),
      entry('b'),
    ] as never);
    vi.mocked(callHook).mockResolvedValueOnce({ decision: 'allow' });
    let t = 0;
    const now = () => (t += 5001);
    const record = vi.fn();
    const out = await dispatchPostToolHooks({
      ...base,
      args: {},
      result: 'raw',
      now,
      metrics: { recordHookCall: record },
    });
    // Hook 'b' never gets called (budget exhausted) and resolves via its
    // default failurePolicy 'fail', which at tool.post withholds the result.
    expect(callHook).toHaveBeenCalledTimes(1);
    expect(out).toContain('b');
    expect(out).not.toContain('raw');
    expect(record).toHaveBeenCalledWith({
      hook: 'b',
      point: 'tool.post',
      decision: 'error',
    });
  });
});

describe('hook enumeration failure (fail open)', () => {
  // A DB/registry outage or a corrupt capability row throwing inside
  // getHookEntries is indistinguishable from "zero hooks registered" — the
  // dispatcher can't tell whether a deny-hook exists, so it fails open
  // rather than denying every tool call for every operator.
  beforeEach(() => {
    vi.mocked(getHookEntries).mockImplementation(() => {
      throw new Error('db gone');
    });
  });

  it('dispatchPreToolHooks allows with the original arguments unchanged', async () => {
    const record = vi.fn();
    await expect(
      dispatchPreToolHooks({
        ...base,
        args: { q: 1 },
        metrics: { recordHookCall: record },
      }),
    ).resolves.toEqual({ decision: 'allow', arguments: { q: 1 } });
    expect(callHook).not.toHaveBeenCalled();
    expect(record).toHaveBeenCalledWith({
      hook: '<enumeration>',
      point: 'tool.pre',
      decision: 'error',
    });
  });

  it('dispatchPostToolHooks returns the original result unchanged', async () => {
    const record = vi.fn();
    await expect(
      dispatchPostToolHooks({
        ...base,
        args: {},
        result: 'raw result',
        metrics: { recordHookCall: record },
      }),
    ).resolves.toBe('raw result');
    expect(callHook).not.toHaveBeenCalled();
    expect(record).toHaveBeenCalledWith({
      hook: '<enumeration>',
      point: 'tool.post',
      decision: 'error',
    });
  });
});

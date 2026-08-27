import { describe, it, expect } from 'vitest';
import { parseHookResponse, isHookableTool } from './types.js';

describe('parseHookResponse', () => {
  it('accepts allow at either point', () => {
    expect(parseHookResponse('tool.pre', { decision: 'allow' })).toEqual({
      decision: 'allow',
    });
    expect(parseHookResponse('tool.post', { decision: 'allow' })).toEqual({
      decision: 'allow',
    });
  });

  it('accepts deny with a reason at tool.pre', () => {
    expect(
      parseHookResponse('tool.pre', { decision: 'deny', reason: 'blocked' }),
    ).toEqual({
      decision: 'deny',
      reason: 'blocked',
    });
  });

  it('defaults a missing deny reason', () => {
    const r = parseHookResponse('tool.pre', { decision: 'deny' });
    expect(r).toEqual({ decision: 'deny', reason: 'denied by hook' });
  });

  it('rejects deny at tool.post — the tool already ran', () => {
    expect(
      parseHookResponse('tool.post', { decision: 'deny', reason: 'x' }),
    ).toEqual({
      error: "decision 'deny' is not valid at tool.post",
    });
  });

  it('requires an arguments object for mutate at tool.pre', () => {
    expect(
      parseHookResponse('tool.pre', {
        decision: 'mutate',
        arguments: { a: 1 },
      }),
    ).toEqual({
      decision: 'mutate',
      arguments: { a: 1 },
    });
    expect(parseHookResponse('tool.pre', { decision: 'mutate' })).toEqual({
      error: "mutate at tool.pre requires an 'arguments' object",
    });
  });

  it('rejects an array as the arguments object for mutate at tool.pre', () => {
    expect(
      parseHookResponse('tool.pre', { decision: 'mutate', arguments: [1, 2] }),
    ).toEqual({
      error: "mutate at tool.pre requires an 'arguments' object",
    });
  });

  it('requires a result string for mutate at tool.post', () => {
    expect(
      parseHookResponse('tool.post', {
        decision: 'mutate',
        result: 'redacted',
      }),
    ).toEqual({
      decision: 'mutate',
      result: 'redacted',
    });
    expect(
      parseHookResponse('tool.post', { decision: 'mutate', result: 42 }),
    ).toEqual({
      error: "mutate at tool.post requires a 'result' string",
    });
  });

  it('rejects junk', () => {
    expect(parseHookResponse('tool.pre', null)).toEqual({
      error: 'response is not an object',
    });
    expect(parseHookResponse('tool.pre', { decision: 'maybe' })).toEqual({
      error: "unknown decision 'maybe'",
    });
  });
});

describe('isHookableTool', () => {
  const internal = new Set([
    'schedule_task',
    'execute_agent',
    'read_user_profile',
  ]);

  it('hooks external tools by default', () => {
    expect(isHookableTool('search_web', internal)).toBe(true);
  });

  it('excludes in-process tools by default', () => {
    expect(isHookableTool('schedule_task', internal)).toBe(false);
    expect(isHookableTool('read_user_profile', internal)).toBe(false);
  });

  it('re-includes execute_agent despite being a static tool', () => {
    expect(isHookableTool('execute_agent', internal)).toBe(true);
  });

  it('never hooks approve_tool_credential, even when named explicitly', () => {
    expect(isHookableTool('approve_tool_credential', internal)).toBe(false);
    expect(
      isHookableTool('approve_tool_credential', internal, [
        'approve_tool_credential',
      ]),
    ).toBe(false);
  });

  it('an explicit tools[] filter overrides the default rule in both directions', () => {
    expect(isHookableTool('schedule_task', internal, ['schedule_task'])).toBe(
      true,
    );
    expect(isHookableTool('search_web', internal, ['schedule_task'])).toBe(
      false,
    );
  });
});

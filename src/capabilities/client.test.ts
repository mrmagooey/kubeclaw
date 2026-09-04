import { describe, it, expect, beforeAll, beforeEach } from 'vitest';
import { _initTestDatabase, __resetDbForTest } from '../db.js';
import { setCapability } from './db.js';
import {
  getMcpEntriesAsync,
  getServiceEntries,
  getWorkflowEntry,
  getHookEntries,
} from './client.js';
import { cacheSchemas } from '../per-group-capabilities/schema-cache.js';

beforeAll(async () => {
  await _initTestDatabase();
});

beforeEach(() => {
  __resetDbForTest();
});

describe('getServiceEntries', () => {
  it('returns service entries for the channel, sorted by order then name', () => {
    setCapability({ kind: 'mcp', name: 'r', image: 'img-r' });
    setCapability({ kind: 'service', name: 'zeta', image: 'img-z', order: 1 });
    setCapability({ kind: 'service', name: 'alpha', image: 'img-a', order: 1 });
    setCapability({ kind: 'service', name: 'first', image: 'img-f', order: 0 });
    const entries = getServiceEntries('*');
    expect(entries.map((e) => e.name)).toEqual(['first', 'alpha', 'zeta']);
    expect(entries.every((e) => e.kind === 'service')).toBe(true);
  });

  it('returns an empty array when no service entry exists', () => {
    setCapability({ kind: 'http', name: 'h', image: 'img-h' });
    expect(getServiceEntries('*')).toEqual([]);
  });

  it('respects channel ACL — excludes entry scoped to a different channel', () => {
    setCapability({
      kind: 'service',
      name: 's-discord',
      image: 'img',
      channels: ['discord'],
    });
    expect(getServiceEntries('telegram')).toEqual([]);
    expect(getServiceEntries('discord').map((e) => e.name)).toEqual([
      's-discord',
    ]);
  });

  it('does not leak apiKey/secret/token fields in the discovery entry', () => {
    setCapability({ kind: 'service', name: 'whisper', image: 'img' });
    const entries = getServiceEntries('*');
    expect(entries).toHaveLength(1);
    expect(JSON.stringify(entries[0])).not.toMatch(/apiKey|secret|token/i);
  });
});

describe('getWorkflowEntry', () => {
  it('returns the workflow entry by name for the channel', () => {
    setCapability({ kind: 'workflow', name: 'dag-runner', image: 'img' });
    setCapability({ kind: 'mcp', name: 'r', image: 'img-r' });
    const entry = getWorkflowEntry('*', 'dag-runner');
    expect(entry?.name).toBe('dag-runner');
    expect(entry?.kind).toBe('workflow');
  });

  it('returns undefined when no workflow entry with that name exists', () => {
    setCapability({ kind: 'http', name: 'h', image: 'img-h' });
    expect(getWorkflowEntry('*', 'dag-runner')).toBeUndefined();
  });

  it('respects channel ACL — excludes entry scoped to a different channel', () => {
    setCapability({
      kind: 'workflow',
      name: 'dag-runner',
      image: 'img',
      channels: ['discord'],
    });
    expect(getWorkflowEntry('telegram', 'dag-runner')).toBeUndefined();
    expect(getWorkflowEntry('discord', 'dag-runner')?.name).toBe('dag-runner');
  });
});

describe('getMcpEntriesAsync', () => {
  it('returns cluster-scoped mcp entries', async () => {
    setCapability({
      name: 'qdrant',
      kind: 'mcp',
      image: 'qdrant:1',
      port: 6333,
    });
    const entries = await getMcpEntriesAsync('telegram', undefined);
    expect(entries).toHaveLength(1);
    expect(entries[0].kind).toBe('mcp');
  });

  it('emits mcp-group entries with pending-schema when no cache', async () => {
    setCapability({
      name: 'echo',
      kind: 'mcp',
      image: 'echo:1',
      scope: 'group',
    });
    const entries = await getMcpEntriesAsync('telegram', undefined);
    const group = entries.find((e) => e.kind === 'mcp-group');
    expect(group?.state).toBe('pending-schema');
  });

  it('emits mcp-group entries with ready + schemas when cached', async () => {
    setCapability({
      name: 'echo',
      kind: 'mcp',
      image: 'echo:1',
      scope: 'group',
    });
    cacheSchemas('echo', 'echo:1', [{ name: 'echo', inputSchema: {} }]);
    const entries = await getMcpEntriesAsync('telegram', undefined);
    const group = entries.find((e) => e.kind === 'mcp-group');
    expect(group?.state).toBe('ready');
    if (group?.kind === 'mcp-group') {
      expect(group.toolSchemas).toHaveLength(1);
    }
  });

  it('respects channel ACL on cluster mcp', async () => {
    setCapability({
      name: 'qdrant',
      kind: 'mcp',
      image: 'q:1',
      channels: ['discord'],
    });
    const tel = await getMcpEntriesAsync('telegram', undefined);
    const dis = await getMcpEntriesAsync('discord', undefined);
    expect(tel).toEqual([]);
    expect(dis).toHaveLength(1);
  });

  it('respects channel ACL on group-scoped capability', async () => {
    setCapability({
      name: 'echo',
      kind: 'mcp',
      image: 'echo:1',
      scope: 'group',
      channels: ['discord'],
    });
    cacheSchemas('echo', 'echo:1', [{ name: 'echo', inputSchema: {} }]);
    const tel = await getMcpEntriesAsync('telegram', undefined);
    const dis = await getMcpEntriesAsync('discord', undefined);
    expect(tel).toEqual([]);
    expect(dis).toHaveLength(1);
  });
});

describe('getHookEntries', () => {
  it('returns only hooks subscribed to the point, ordered by order then name', () => {
    setCapability({
      kind: 'hook',
      name: 'zeta',
      image: 'i:1',
      hookPoints: ['tool.pre'],
      order: 1,
    });
    setCapability({
      kind: 'hook',
      name: 'alpha',
      image: 'i:1',
      hookPoints: ['tool.pre'],
      order: 1,
    });
    setCapability({
      kind: 'hook',
      name: 'first',
      image: 'i:1',
      hookPoints: ['tool.pre'],
      order: 0,
    });
    setCapability({
      kind: 'hook',
      name: 'post-only',
      image: 'i:1',
      hookPoints: ['tool.post'],
    });

    expect(getHookEntries('http', 'tool.pre').map((e) => e.name)).toEqual([
      'first',
      'alpha',
      'zeta',
    ]);
    expect(getHookEntries('http', 'tool.post').map((e) => e.name)).toEqual([
      'post-only',
    ]);
  });
});

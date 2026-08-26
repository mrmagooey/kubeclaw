import { describe, it, expect, beforeAll, beforeEach } from 'vitest';
import { _initTestDatabase, __resetDbForTest } from '../db.js';
import { setCapability } from './db.js';
import {
  getMcpEntriesAsync,
  getTranscriptionEntry,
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

describe('getTranscriptionEntry', () => {
  it('returns the first transcription entry for the channel', () => {
    setCapability({ kind: 'mcp', name: 'r', image: 'img-r' });
    setCapability({ kind: 'transcription', name: 't', image: 'img-t' });
    const entry = getTranscriptionEntry('*');
    expect(entry?.name).toBe('t');
    expect(entry?.kind).toBe('transcription');
  });

  it('returns undefined when no transcription entry exists', () => {
    setCapability({ kind: 'http', name: 'h', image: 'img-h' });
    expect(getTranscriptionEntry('*')).toBeUndefined();
  });

  it('respects channel ACL — excludes entry scoped to a different channel', () => {
    setCapability({
      kind: 'transcription',
      name: 't-discord',
      image: 'img',
      channels: ['discord'],
    });
    expect(getTranscriptionEntry('telegram')).toBeUndefined();
    expect(getTranscriptionEntry('discord')?.name).toBe('t-discord');
  });

  it('does not leak apiKey/secret/token fields in the discovery entry', () => {
    setCapability({ kind: 'transcription', name: 'whisper', image: 'img' });
    const entry = getTranscriptionEntry('*');
    expect(entry).toBeDefined();
    expect(JSON.stringify(entry)).not.toMatch(/apiKey|secret|token/i);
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

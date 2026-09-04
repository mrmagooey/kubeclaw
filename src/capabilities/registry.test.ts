import { describe, it, expect, vi, beforeEach, beforeAll } from 'vitest';

const mockApply = vi.hoisted(() => vi.fn().mockResolvedValue(undefined));
const mockDelete = vi.hoisted(() => vi.fn().mockResolvedValue(undefined));
const mockPublish = vi.hoisted(() => vi.fn().mockResolvedValue(1));
const mockGetCachedSchemas = vi.hoisted(() => vi.fn(() => null));

vi.mock('./reconciler.js', () => ({
  applySpec: mockApply,
  deleteSpec: mockDelete,
  reconcileAllOnStartup: vi.fn().mockResolvedValue(undefined),
}));
vi.mock('../k8s/redis-client.js', () => ({
  getRedisClient: vi.fn(() => ({ publish: mockPublish })),
  getControlChannel: (n: string) => `kubeclaw:control:${n}`,
}));
vi.mock('../logger.js', () => ({
  logger: { info: vi.fn(), warn: vi.fn(), error: vi.fn(), debug: vi.fn() },
}));
vi.mock('../per-group-capabilities/schema-cache.js', () => ({
  getCachedSchemas: mockGetCachedSchemas,
}));

import {
  installCapability,
  removeCapability,
  listCapabilities,
  getEntriesForChannel,
  notifyAllChannels,
  specToDiscoveryEntry,
} from './registry.js';
import { _initTestDatabase, __resetDbForTest } from '../db.js';

beforeAll(async () => {
  await _initTestDatabase();
});

beforeEach(() => {
  __resetDbForTest();
  mockApply.mockClear();
  mockDelete.mockClear();
  mockPublish.mockClear();
  mockGetCachedSchemas.mockClear();
});

describe('registry', () => {
  it('install persists, applies, and notifies channels', async () => {
    await installCapability({
      kind: 'mcp',
      name: 'weather',
      image: 'mcp/weather:1.0',
    });
    expect(mockApply).toHaveBeenCalledOnce();
    expect(listCapabilities()).toHaveLength(1);
    expect(mockPublish).toHaveBeenCalled();
  });

  it('remove deletes K8s resources, removes DB row, notifies', async () => {
    await installCapability({
      kind: 'mcp',
      name: 'weather',
      image: 'mcp/weather:1.0',
    });
    mockPublish.mockClear();
    await removeCapability('weather');
    expect(mockDelete).toHaveBeenCalledOnce();
    expect(listCapabilities()).toHaveLength(0);
    expect(mockPublish).toHaveBeenCalled();
  });

  it('install of a group-scoped spec persists and notifies but never applies K8s resources', async () => {
    await installCapability({
      kind: 'mcp',
      name: 'filesystem',
      image: 'kubeclaw-agent:latest',
      scope: 'group',
    });
    expect(mockApply).not.toHaveBeenCalled();
    expect(listCapabilities()).toHaveLength(1);
    expect(mockPublish).toHaveBeenCalled();
  });

  it('install of a cluster-scoped spec still applies K8s resources', async () => {
    await installCapability({
      kind: 'mcp',
      name: 'weather',
      image: 'mcp/weather:1.0',
      scope: 'cluster',
    });
    expect(mockApply).toHaveBeenCalledOnce();
  });

  it('remove of a group-scoped spec deletes the DB row but never deletes K8s resources', async () => {
    await installCapability({
      kind: 'mcp',
      name: 'filesystem',
      image: 'kubeclaw-agent:latest',
      scope: 'group',
    });
    mockPublish.mockClear();
    await removeCapability('filesystem');
    expect(mockDelete).not.toHaveBeenCalled();
    expect(listCapabilities()).toHaveLength(0);
    expect(mockPublish).toHaveBeenCalled();
  });

  it('install of a duplicate name updates the spec', async () => {
    await installCapability({
      kind: 'mcp',
      name: 'weather',
      image: 'mcp/weather:1.0',
    });
    await installCapability({
      kind: 'mcp',
      name: 'weather',
      image: 'mcp/weather:2.0',
    });
    const list = listCapabilities();
    expect(list).toHaveLength(1);
    expect(list[0].image).toBe('mcp/weather:2.0');
  });

  it('getEntriesForChannel returns only ACL-allowed entries', async () => {
    await installCapability({
      kind: 'mcp',
      name: 'public-mcp',
      image: 'mcp/public:1.0',
    });
    await installCapability({
      kind: 'mcp',
      name: 'slack-only',
      image: 'mcp/slack:1.0',
      channels: ['slack'],
    });
    await installCapability({
      kind: 'mcp',
      name: 'discord-only',
      image: 'mcp/discord:1.0',
      channels: ['discord'],
    });

    expect(
      getEntriesForChannel('slack')
        .map((e) => e.name)
        .sort(),
    ).toEqual(['public-mcp', 'slack-only']);
    expect(
      getEntriesForChannel('http')
        .map((e) => e.name)
        .sort(),
    ).toEqual(['public-mcp']);
  });

  it("remove notifies a non-standard channel name that was ACL'd to the removed spec", async () => {
    await installCapability({
      kind: 'mcp',
      name: 'mychan-only',
      image: 'mcp/x:1.0',
      channels: ['mychan'], // not in KNOWN_CHANNELS
    });
    mockPublish.mockClear();
    await removeCapability('mychan-only');
    // mockPublish was called for each targeted channel, including mychan.
    const publishedChannels = mockPublish.mock.calls.map((c) => c[0] as string);
    expect(publishedChannels).toContain('kubeclaw:control:mychan');
  });

  describe('endpoint scheme', () => {
    it('defaults to http://', () => {
      const entry = specToDiscoveryEntry({
        kind: 'http',
        name: 'web',
        image: 'nginx',
        port: 8080,
      });
      expect(entry.endpoint).toBe('http://kubeclaw-cap-web:8080');
    });

    it('honors endpointScheme', () => {
      const entry = specToDiscoveryEntry({
        kind: 'http',
        name: 'maindb',
        image: 'postgres:16',
        port: 5432,
        endpointScheme: 'postgresql',
      });
      expect(entry.endpoint).toBe('postgresql://kubeclaw-cap-maindb:5432');
    });
  });

  describe('service discovery entry', () => {
    it('defaults rpcs, effect and order', () => {
      const entry = specToDiscoveryEntry({
        kind: 'service',
        name: 'rag',
        image: 'x/rag:1',
      });
      if (entry.kind !== 'service') throw new Error('expected service entry');
      expect(entry.kindMetadata).toEqual({
        rpcs: ['preprocess'],
        effect: 'augment',
        order: 100,
      });
      expect(entry.endpoint).toBe('http://kubeclaw-cap-rag:8080');
    });

    it('passes explicit rpcs, effect and order through to kindMetadata', () => {
      const entry = specToDiscoveryEntry({
        kind: 'service',
        name: 'transcribe',
        image: 'x/transcribe:1',
        port: 9000,
        rpcs: ['preprocess', 'post_turn'],
        effect: 'transform',
        order: 10,
      });
      if (entry.kind !== 'service') throw new Error('expected service entry');
      expect(entry.kindMetadata).toEqual({
        rpcs: ['preprocess', 'post_turn'],
        effect: 'transform',
        order: 10,
      });
      expect(entry.endpoint).toBe('http://kubeclaw-cap-transcribe:9000');
    });
  });

  describe('installCapability — service validation', () => {
    it('rejects an unknown rpc', async () => {
      await expect(
        installCapability({
          kind: 'service',
          name: 's',
          image: 'img',
          rpcs: ['bogus' as never],
        }),
      ).rejects.toThrow(/unknown rpcs/);
    });

    it('rejects an unknown effect', async () => {
      await expect(
        installCapability({
          kind: 'service',
          name: 's',
          image: 'img',
          effect: 'bogus' as never,
        }),
      ).rejects.toThrow(/'effect' must be/);
    });

    it('accepts a valid service', async () => {
      await expect(
        installCapability({
          kind: 'service',
          name: 's',
          image: 'img',
          rpcs: ['preprocess', 'post_turn'],
          effect: 'transform',
        }),
      ).resolves.toBeUndefined();
    });
  });

  describe('workflow discovery entry', () => {
    it('emits a workflow entry with the default port endpoint', () => {
      const entry = specToDiscoveryEntry({
        kind: 'workflow',
        name: 'dag-runner',
        image: 'kubeclaw-workflow-engine:latest',
      });
      if (entry.kind !== 'workflow') throw new Error('expected workflow entry');
      expect(entry.endpoint).toBe('http://kubeclaw-cap-dag-runner:3000');
      expect(entry.kindMetadata).toEqual({});
    });

    it('honours an explicit port', () => {
      const entry = specToDiscoveryEntry({
        kind: 'workflow',
        name: 'dag-runner',
        image: 'img',
        port: 8080,
      });
      if (entry.kind !== 'workflow') throw new Error('expected workflow entry');
      expect(entry.endpoint).toBe('http://kubeclaw-cap-dag-runner:8080');
    });
  });

  describe('notifyAllChannels — group-scoped capabilities', () => {
    it('includes mcp-group entries in the published payload', async () => {
      // Setup: install a group-scoped echo capability + cache its schemas.
      await installCapability({
        kind: 'mcp',
        name: 'echo',
        image: 'echo:1',
        scope: 'group',
      });

      // Mock the schema cache to return a mock schema.
      mockGetCachedSchemas.mockReturnValue([{ name: 'echo', inputSchema: {} }]);

      mockPublish.mockClear();
      await notifyAllChannels();

      // Find the published payload for the 'http' channel (a known channel).
      const httpPublishCall = mockPublish.mock.calls.find(
        (call) => call[0] === 'kubeclaw:control:http',
      );
      expect(httpPublishCall).toBeDefined();

      // Parse the payload and extract the capabilities.
      const payload = JSON.parse(httpPublishCall![1] as string);
      const entries = JSON.parse(payload.capabilities);

      // Verify that a mcp-group entry for 'echo' is present.
      const groupEntry = entries.find(
        (e: { kind: string; name: string }) =>
          e.kind === 'mcp-group' && e.name === 'echo',
      );
      expect(groupEntry).toBeDefined();
      expect(groupEntry?.state).toBe('ready');
      expect(groupEntry?.toolSchemas).toBeDefined();
    });
  });

  describe('specToDiscoveryEntry — hook', () => {
    it('defaults every kindMetadata field', () => {
      const entry = specToDiscoveryEntry({
        kind: 'hook',
        name: 'guard',
        image: 'example/guard:1',
        hookPoints: ['tool.pre', 'tool.post'],
      });
      expect(entry).toEqual({
        name: 'guard',
        kind: 'hook',
        endpoint: 'http://kubeclaw-cap-guard:8080',
        kindMetadata: {
          hookPoints: ['tool.pre', 'tool.post'],
          order: 0,
          failurePolicy: 'fail',
          timeoutMs: 3000,
          path: '/hook',
        },
      });
    });

    it('clamps timeoutMs to the 10s hard cap and passes tools through', () => {
      const entry = specToDiscoveryEntry({
        kind: 'hook',
        name: 'guard',
        image: 'example/guard:1',
        hookPoints: ['tool.pre'],
        timeoutMs: 60_000,
        tools: ['search_web'],
        failurePolicy: 'ignore',
        order: 5,
      });
      expect(entry.kindMetadata).toMatchObject({
        timeoutMs: 10_000,
        tools: ['search_web'],
        failurePolicy: 'ignore',
        order: 5,
      });
    });
  });

  describe('installCapability — hook validation', () => {
    const hook = (overrides: Record<string, unknown> = {}) => ({
      kind: 'hook' as const,
      name: 'guard',
      image: 'example/guard:1',
      hookPoints: ['tool.pre'],
      ...overrides,
    });

    it('installs a valid hook spec', async () => {
      await installCapability(hook());
      expect(listCapabilities()).toHaveLength(1);
      expect(mockApply).toHaveBeenCalledOnce();
    });

    it('rejects a missing hookPoints', async () => {
      const spec = hook();
      delete (spec as Record<string, unknown>).hookPoints;
      await expect(installCapability(spec)).rejects.toThrow(
        /guard.*hookPoints/is,
      );
      expect(listCapabilities()).toHaveLength(0);
      expect(mockApply).not.toHaveBeenCalled();
    });

    it('rejects a non-array hookPoints', async () => {
      await expect(
        installCapability(hook({ hookPoints: 'tool.pre' })),
      ).rejects.toThrow(/guard.*hookPoints/is);
      expect(listCapabilities()).toHaveLength(0);
    });

    it('rejects an empty hookPoints array', async () => {
      await expect(installCapability(hook({ hookPoints: [] }))).rejects.toThrow(
        /guard.*hookPoints/is,
      );
      expect(listCapabilities()).toHaveLength(0);
    });

    it('rejects an unknown hook point', async () => {
      await expect(
        installCapability(hook({ hookPoints: ['tool.before'] })),
      ).rejects.toThrow(/guard.*tool\.before/is);
      expect(listCapabilities()).toHaveLength(0);
    });

    it('rejects an empty tools allowlist', async () => {
      await expect(installCapability(hook({ tools: [] }))).rejects.toThrow(
        /guard.*tools/is,
      );
      expect(listCapabilities()).toHaveLength(0);
    });

    it('allows an absent tools field', async () => {
      await installCapability(hook());
      expect(listCapabilities()).toHaveLength(1);
    });

    it('does not clamp timeoutMs into a rejection', async () => {
      await installCapability(hook({ timeoutMs: 60_000 }));
      expect(listCapabilities()).toHaveLength(1);
    });

    it('leaves non-hook kinds unaffected', async () => {
      await installCapability({
        kind: 'mcp',
        name: 'weather',
        image: 'mcp/weather:1.0',
      });
      expect(listCapabilities()).toHaveLength(1);
    });
  });
});

import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { _initTestDatabase } from '../db.js';

const mockXread = vi.hoisted(() => vi.fn());
const mockXrevrange = vi.hoisted(() => vi.fn().mockResolvedValue([]));
const mockXadd = vi.hoisted(() => vi.fn().mockResolvedValue('1-0'));
const mockExpire = vi.hoisted(() => vi.fn().mockResolvedValue(1));

vi.mock('../k8s/redis-client.js', () => ({
  getRedisClient: vi.fn(() => ({
    xread: mockXread,
    xrevrange: mockXrevrange,
    xadd: mockXadd,
    expire: mockExpire,
    publish: vi.fn().mockResolvedValue(1),
  })),
  // Dedicated stream-watcher connection used by watchRequests().
  getRedisStreamWatcher: vi.fn(() => ({
    xread: mockXread,
    xrevrange: mockXrevrange,
    xadd: mockXadd,
  })),
  // Each blocking-XREAD watcher gets its own fresh connection via this factory.
  createStreamWatcherClient: vi.fn(() => ({
    xread: mockXread,
    xrevrange: mockXrevrange,
    xadd: mockXadd,
  })),
  getControlChannel: (n: string) => `kubeclaw:control:${n}`,
  getDiscoveryRequestStream: () => 'kubeclaw:discovery:request',
  getDiscoveryResponseKey: (id: string) => `kubeclaw:discovery:response:${id}`,
}));
vi.mock('../logger.js', () => ({
  logger: { info: vi.fn(), warn: vi.fn(), error: vi.fn(), debug: vi.fn() },
}));
vi.mock('./reconciler.js', () => ({
  applySpec: vi.fn().mockResolvedValue(undefined),
  deleteSpec: vi.fn().mockResolvedValue(undefined),
  reconcileAllOnStartup: vi.fn().mockResolvedValue(undefined),
}));

import {
  startDiscoveryWatcher,
  stopDiscoveryWatcher,
  __handleRequestForTest,
  handleDiscoveryRequestFields,
  setDiscoveryDeps,
  _resetDiscoveryDepsForTest,
} from './discovery.js';
import { logger } from '../logger.js';
import type { OrchestratorMetrics } from '../metrics/orchestrator.js';
import { __resetDbForTest } from '../db.js';
import { installCapability } from './registry.js';
import { setCapability } from './db.js';
import { FakePerGroupK8sClient } from '../per-group-capabilities/k8s-client.js';
import { upsertInstance } from '../per-group-capabilities/db.js';
import { groupHash } from '../per-group-capabilities/hash.js';
import type { CapabilityDiscoveryEntry } from './types.js';

/** Extract the JSON `result` field payload from an `xadd` call's arg list. */
function xaddResult(call: unknown[]): unknown {
  return JSON.parse(call[call.length - 1] as string);
}

beforeEach(async () => {
  // Initialize the in-memory DB once before each test
  await _initTestDatabase();
  __resetDbForTest();
  mockXadd.mockClear();
  mockExpire.mockClear();
  mockXread.mockClear();
});

describe('discovery', () => {
  it('answers a by-name request with a single entry', async () => {
    await installCapability({
      kind: 'mcp',
      name: 'weather',
      image: 'mcp/weather:1.0',
    });
    await __handleRequestForTest({ requestId: 'r1', capability: 'weather' });
    const call = mockXadd.mock.calls[0];
    expect(call[0]).toBe('kubeclaw:discovery:response:r1');
    expect(call.slice(1, -2)).toEqual(['MAXLEN', '~', '1', '*']);
    expect(call.at(-2)).toBe('result');
    const response = xaddResult(call) as Array<{
      name: string;
      kind: string;
    }>;
    expect(response).toHaveLength(1);
    expect(response[0].kind).toBe('mcp');
    expect(mockExpire).toHaveBeenCalledWith(
      'kubeclaw:discovery:response:r1',
      30,
    );
  });

  it('returns capabilities filtered by channel ACL', async () => {
    await installCapability({
      kind: 'mcp',
      name: 'private',
      image: 'mcp/private:1.0',
      channels: ['slack'],
    });
    await installCapability({
      kind: 'mcp',
      name: 'public',
      image: 'mcp/public:1.0',
    });
    await __handleRequestForTest({ requestId: 'r2', channel: 'http' });
    const response = xaddResult(mockXadd.mock.calls[0]) as Array<{
      name: string;
    }>;
    expect(response.map((r) => r.name).sort()).toEqual(['public']);
  });

  it('startDiscoveryWatcher is idempotent — second call is a no-op', () => {
    mockXrevrange.mockClear();
    startDiscoveryWatcher();
    startDiscoveryWatcher();
    // resolveStreamTip uses xrevrange; the second start would call it a second time
    // if it weren't guarded. The watch loop is async — wait a microtask so the loop body
    // begins executing before we count.
    return Promise.resolve().then(() => {
      expect(mockXrevrange).toHaveBeenCalledTimes(1);
      stopDiscoveryWatcher();
    });
  });

  it('returns empty array for unknown capability name', async () => {
    await __handleRequestForTest({
      requestId: 'r3',
      capability: 'does-not-exist',
    });
    const response = xaddResult(mockXadd.mock.calls[0]);
    expect(response).toEqual([]);
  });

  it('denies a by-name request when channel ACL excludes the requester', async () => {
    await installCapability({
      kind: 'mcp',
      name: 'slack-only',
      image: 'mcp/x:1.0',
      channels: ['slack'],
    });
    await __handleRequestForTest({
      requestId: 'r4',
      capability: 'slack-only',
      channel: 'http',
    });
    const response = xaddResult(mockXadd.mock.calls[0]);
    expect(response).toEqual([]);
  });

  it('denies a by-name request without channel for ACL-restricted spec', async () => {
    await installCapability({
      kind: 'mcp',
      name: 'restricted',
      image: 'mcp/x:1.0',
      channels: ['slack'],
    });
    await __handleRequestForTest({
      requestId: 'rNoChan',
      capability: 'restricted',
    });
    const response = xaddResult(mockXadd.mock.calls[0]);
    expect(response).toEqual([]);
  });

  it('allows a by-name request without channel for unrestricted spec', async () => {
    await installCapability({
      kind: 'mcp',
      name: 'public',
      image: 'mcp/p:1.0',
    });
    await __handleRequestForTest({ requestId: 'rOpen', capability: 'public' });
    const response = xaddResult(mockXadd.mock.calls[0]);
    expect(response).toHaveLength(1);
    expect(response[0].name).toBe('public');
  });
});

describe('discovery for group-scoped capability', () => {
  afterEach(() => {
    _resetDiscoveryDepsForTest();
  });

  it('triggers scale-up and returns the per-group endpoint', async () => {
    setCapability({
      kind: 'mcp',
      name: 'echo',
      image: 'echo:1',
      scope: 'group',
    });

    const client = new FakePerGroupK8sClient();
    const hash = groupHash('Family');
    const depName = `mcp-echo-${hash}`;
    upsertInstance({
      groupFolder: 'Family',
      capabilityName: 'echo',
      groupHash: hash,
      deploymentName: depName,
      serviceName: depName,
    });
    await client.applyDeployment({
      apiVersion: 'apps/v1',
      kind: 'Deployment',
      metadata: { name: depName, namespace: 'kubeclaw' },
      spec: {
        replicas: 0,
        selector: { matchLabels: {} },
        template: { metadata: {}, spec: { containers: [] } },
      },
    });
    // Mark the deployment ready after a short delay so scale-up resolves.
    setTimeout(() => client.markReady('kubeclaw', depName), 10);

    setDiscoveryDeps({
      perGroupK8sClient: client,
      namespace: 'kubeclaw',
      discoveryTimeoutMs: 1000,
    });

    mockXadd.mockClear();
    await __handleRequestForTest({
      requestId: 'grp-ready',
      capability: 'echo',
      group: 'Family',
    });

    expect(mockXadd).toHaveBeenCalledOnce();
    const response = xaddResult(
      mockXadd.mock.calls[0],
    ) as CapabilityDiscoveryEntry[];
    expect(response).toHaveLength(1);
    const entry = response[0];
    expect(entry.state).toBe('ready');
    expect(entry.endpoint).toContain(depName);
    expect(entry.endpoint).toContain('kubeclaw');
  });

  it('returns state=failed when the per-group Deployment never becomes ready', async () => {
    setCapability({
      kind: 'mcp',
      name: 'echo',
      image: 'echo:1',
      scope: 'group',
    });

    const client = new FakePerGroupK8sClient();
    const hash = groupHash('Family');
    const depName = `mcp-echo-${hash}`;
    upsertInstance({
      groupFolder: 'Family',
      capabilityName: 'echo',
      groupHash: hash,
      deploymentName: depName,
      serviceName: depName,
    });
    await client.applyDeployment({
      apiVersion: 'apps/v1',
      kind: 'Deployment',
      metadata: { name: depName, namespace: 'kubeclaw' },
      spec: {
        replicas: 0,
        selector: { matchLabels: {} },
        template: { metadata: {}, spec: { containers: [] } },
      },
    });
    // Never mark ready → waitForReady will timeout.

    setDiscoveryDeps({
      perGroupK8sClient: client,
      namespace: 'kubeclaw',
      discoveryTimeoutMs: 50,
    });

    mockXadd.mockClear();
    await __handleRequestForTest({
      requestId: 'grp-fail',
      capability: 'echo',
      group: 'Family',
    });

    expect(mockXadd).toHaveBeenCalledOnce();
    const response = xaddResult(
      mockXadd.mock.calls[0],
    ) as CapabilityDiscoveryEntry[];
    expect(response).toHaveLength(1);
    const entry = response[0];
    expect(entry.state).toBe('failed');
    expect(entry.error).toBeTruthy();
  });
});

describe('handleDiscoveryRequestFields: validation', () => {
  it('logs and skips a request with an unexpected field, without writing a response', async () => {
    mockXadd.mockClear();
    vi.mocked(logger.warn).mockClear();

    await handleDiscoveryRequestFields({
      requestId: 'r1',
      capability: 'weather',
      bogus: 'x',
    });

    expect(mockXadd).not.toHaveBeenCalled();
    expect(logger.warn).toHaveBeenCalledWith(
      expect.objectContaining({ reason: expect.stringMatching(/bogus/) }),
      'Rejected discovery request',
    );
  });

  it('increments the rejection metric on a malformed request, and not on a well-formed one', async () => {
    mockXadd.mockClear();
    const recordIpcRejected = vi.fn();
    const metrics = { recordIpcRejected } as unknown as OrchestratorMetrics;

    await handleDiscoveryRequestFields(
      { requestId: 'r-bad', capability: 'weather', bogus: 'x' },
      metrics,
    );
    expect(recordIpcRejected).toHaveBeenCalledWith({
      stream: 'kubeclaw:discovery:request',
    });

    recordIpcRejected.mockClear();
    await handleDiscoveryRequestFields({ requestId: 'r-good' }, metrics);
    expect(recordIpcRejected).not.toHaveBeenCalled();
  });
});

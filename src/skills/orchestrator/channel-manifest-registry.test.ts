import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import {
  registerChannelManifest,
  listChannelManifestOverrides,
} from './channel-manifest-registry.js';
import { _initTestDatabase, __resetDbForTest, db } from '../../db.js';
import * as dbModule from '../../db.js';

const IMAGE = 'ghcr.io/kubeclaw/channel-irc:1';

describe('channel_manifest_overrides table', () => {
  beforeEach(async () => {
    await _initTestDatabase();
    __resetDbForTest();
  });

  it('table exists after schema init', () => {
    const result = db.exec(
      `SELECT name FROM sqlite_master WHERE type='table' AND name='channel_manifest_overrides'`,
    );
    expect(result.length).toBeGreaterThan(0);
    expect(result[0].values[0][0]).toBe('channel_manifest_overrides');
  });
});

describe('registerChannelManifest', () => {
  beforeEach(async () => {
    await _initTestDatabase();
    __resetDbForTest();
  });

  it('inserts a valid manifest', () => {
    const r = registerChannelManifest({
      channel_type: 'irc',
      image: IMAGE,
      registered_by: 'admin',
    });
    expect(r.ok).toBe(true);
    if (!r.ok) return;
    expect(r.source).toBe('admin-registered');
    const list = listChannelManifestOverrides();
    expect(list).toHaveLength(1);
    expect(list[0].image).toBe(IMAGE);
  });

  it('persists to disk so the write survives a process restart (regression)', () => {
    // registerChannelManifest previously mutated the in-memory sql.js db but
    // never called saveDatabase(), so the row never reached messages.db.
    // Invisible in the single long-lived orchestrator process, but every
    // e2e assertion that reads back state from a *separate* `kubectl exec`
    // process (a fresh initDatabase() load from disk) saw nothing —
    // see e2e/results/sig3-channel-manifest-registry.log (AC2/AC4/AC5).
    const saveSpy = vi.spyOn(dbModule, 'saveDatabase');
    const r = registerChannelManifest({
      channel_type: 'irc',
      image: IMAGE,
      registered_by: 'admin',
    });
    expect(r.ok).toBe(true);
    expect(saveSpy).toHaveBeenCalled();
    saveSpy.mockRestore();
  });

  it('defaults jid_prefix to `${channel_type}:` when omitted', () => {
    registerChannelManifest({
      channel_type: 'irc',
      image: IMAGE,
      registered_by: 'admin',
    });
    const list = listChannelManifestOverrides();
    expect(list[0].jid_prefix).toBe('irc:');
  });

  it('honours an explicit jid_prefix', () => {
    registerChannelManifest({
      channel_type: 'irc',
      image: IMAGE,
      jid_prefix: 'irc-eu:',
      registered_by: 'admin',
    });
    const list = listChannelManifestOverrides();
    expect(list[0].jid_prefix).toBe('irc-eu:');
  });

  it('rejects a missing image', () => {
    const r = registerChannelManifest({
      channel_type: 'irc',
      image: '',
      registered_by: 'admin',
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toMatch(/image/i);
  });

  it('rejects a channel_type that does not match /^[a-z][a-z0-9-]*$/', () => {
    const r = registerChannelManifest({
      channel_type: 'IRC_v2',
      image: IMAGE,
      registered_by: 'admin',
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toMatch(/channel_type/i);
  });

  it('rejects an image outside CHANNEL_IMAGE_ALLOWLIST and writes nothing', async () => {
    vi.stubEnv('CHANNEL_IMAGE_ALLOWLIST', 'ghcr.io/kubeclaw/*');
    vi.resetModules();
    const { registerChannelManifest: register } =
      await import('./channel-manifest-registry.js');
    const { listChannelManifestOverrides: list } =
      await import('./channel-manifest-registry.js');
    const { _initTestDatabase: init, __resetDbForTest: reset } =
      await import('../../db.js');
    await init();
    reset();
    const r = register({
      channel_type: 'irc',
      image: 'docker.io/evil/irc:1',
      registered_by: 'admin',
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toMatch(/CHANNEL_IMAGE_ALLOWLIST/);
    expect(list()).toHaveLength(0);
    vi.unstubAllEnvs();
    vi.resetModules();
  });

  it('triggers reconcile after successful insert', async () => {
    const reconcile = vi.fn().mockResolvedValue(undefined);
    registerChannelManifest(
      { channel_type: 'irc', image: IMAGE, registered_by: 'admin' },
      reconcile,
    );
    await Promise.resolve();
    expect(reconcile).toHaveBeenCalledOnce();
  });
});

describe('registerChannelManifest http_port', () => {
  beforeEach(async () => {
    await _initTestDatabase();
    __resetDbForTest();
  });

  it('persists httpPort 4080 when provided', () => {
    const r = registerChannelManifest({
      channel_type: 'irc',
      image: IMAGE,
      httpPort: 4080,
      registered_by: 'admin',
    });
    expect(r.ok).toBe(true);
    const list = listChannelManifestOverrides();
    expect(list).toHaveLength(1);
    expect(list[0].http_port).toBe(4080);
  });

  it('entry has no http_port (undefined) when not provided', () => {
    registerChannelManifest({
      channel_type: 'irc',
      image: IMAGE,
      registered_by: 'admin',
    });
    const list = listChannelManifestOverrides();
    expect(list[0].http_port).toBeUndefined();
  });

  it('rejects httpPort 80 (below 1024) with descriptive error', () => {
    const r = registerChannelManifest({
      channel_type: 'irc',
      image: IMAGE,
      httpPort: 80,
      registered_by: 'admin',
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toMatch(/httpPort/i);
    expect(r.error).toMatch(/1024/);
  });

  it('rejects httpPort 70000 (above 65535) with descriptive error', () => {
    const r = registerChannelManifest({
      channel_type: 'irc',
      image: IMAGE,
      httpPort: 70000,
      registered_by: 'admin',
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toMatch(/httpPort/i);
    expect(r.error).toMatch(/65535/);
  });
});

describe('registerChannelManifest sidecar', () => {
  beforeEach(async () => {
    await _initTestDatabase();
    __resetDbForTest();
  });

  const VALID_SIDECAR = {
    image: 'bbernhard/signal-cli-rest-api:0.93',
    port: 8080,
    sessionMountPath: '/home/signal-api/.local/share/signal-cli',
    sessionStorageGi: 2,
  };

  it('registers a valid sidecar and persists it', () => {
    const r = registerChannelManifest({
      channel_type: 'signal',
      image: 'ghcr.io/kubeclaw/channel-signal:1',
      sidecar: VALID_SIDECAR,
      registered_by: 'admin',
    });
    expect(r.ok).toBe(true);
    const list = listChannelManifestOverrides();
    expect(list).toHaveLength(1);
    expect(list[0].sidecar).toEqual(VALID_SIDECAR);
  });

  it('stores optional sidecar fields when provided', () => {
    const r = registerChannelManifest({
      channel_type: 'signal',
      image: 'ghcr.io/kubeclaw/channel-signal:1',
      sidecar: {
        ...VALID_SIDECAR,
        env: [{ name: 'MODE', value: 'normal' }],
        healthPath: '/v1/about',
        egressPorts: [443],
      },
      registered_by: 'admin',
    });
    expect(r.ok).toBe(true);
    const list = listChannelManifestOverrides();
    expect(list[0].sidecar?.env).toEqual([{ name: 'MODE', value: 'normal' }]);
    expect(list[0].sidecar?.healthPath).toBe('/v1/about');
    expect(list[0].sidecar?.egressPorts).toEqual([443]);
  });

  it('rejects sidecar with missing image', () => {
    const r = registerChannelManifest({
      channel_type: 'signal',
      image: 'ghcr.io/kubeclaw/channel-signal:1',
      sidecar: { ...VALID_SIDECAR, image: '' },
      registered_by: 'admin',
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toMatch(/image/i);
  });

  it('rejects sidecar with missing port (zero)', () => {
    const r = registerChannelManifest({
      channel_type: 'signal',
      image: 'ghcr.io/kubeclaw/channel-signal:1',
      sidecar: { ...VALID_SIDECAR, port: 0 },
      registered_by: 'admin',
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toMatch(/port/i);
  });

  it('rejects sidecar with port above 65535', () => {
    const r = registerChannelManifest({
      channel_type: 'signal',
      image: 'ghcr.io/kubeclaw/channel-signal:1',
      sidecar: { ...VALID_SIDECAR, port: 70000 },
      registered_by: 'admin',
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toMatch(/port/i);
  });

  it('accepts a valid mid-range port (1234)', () => {
    const r = registerChannelManifest({
      channel_type: 'signal',
      image: 'ghcr.io/kubeclaw/channel-signal:1',
      sidecar: { ...VALID_SIDECAR, port: 1234 },
      registered_by: 'admin',
    });
    expect(r.ok).toBe(true);
  });

  it('rejects sidecar with missing sessionMountPath', () => {
    const r = registerChannelManifest({
      channel_type: 'signal',
      image: 'ghcr.io/kubeclaw/channel-signal:1',
      sidecar: { ...VALID_SIDECAR, sessionMountPath: '' },
      registered_by: 'admin',
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toMatch(/sessionMountPath/i);
  });

  it('rejects sidecar with non-absolute sessionMountPath', () => {
    const r = registerChannelManifest({
      channel_type: 'signal',
      image: 'ghcr.io/kubeclaw/channel-signal:1',
      sidecar: { ...VALID_SIDECAR, sessionMountPath: 'relative/path' },
      registered_by: 'admin',
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toMatch(/sessionMountPath/i);
  });

  it('rejects sidecar with sessionStorageGi = 0', () => {
    const r = registerChannelManifest({
      channel_type: 'signal',
      image: 'ghcr.io/kubeclaw/channel-signal:1',
      sidecar: { ...VALID_SIDECAR, sessionStorageGi: 0 },
      registered_by: 'admin',
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toMatch(/sessionStorageGi/i);
  });

  it('rejects egressPorts containing an out-of-range port (70000)', () => {
    const r = registerChannelManifest({
      channel_type: 'signal',
      image: 'ghcr.io/kubeclaw/channel-signal:1',
      sidecar: { ...VALID_SIDECAR, egressPorts: [443, 70000] },
      registered_by: 'admin',
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toMatch(/egressPorts/i);
  });

  it('accepts egressPorts: [443]', () => {
    const r = registerChannelManifest({
      channel_type: 'signal',
      image: 'ghcr.io/kubeclaw/channel-signal:1',
      sidecar: { ...VALID_SIDECAR, egressPorts: [443] },
      registered_by: 'admin',
    });
    expect(r.ok).toBe(true);
  });

  it('rejects env entry with empty name', () => {
    const r = registerChannelManifest({
      channel_type: 'signal',
      image: 'ghcr.io/kubeclaw/channel-signal:1',
      sidecar: { ...VALID_SIDECAR, env: [{ name: '', value: 'x' }] },
      registered_by: 'admin',
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toMatch(/env/i);
  });

  it('accepts sidecar with runAsUser=101 (nginx-unprivileged uid)', () => {
    const r = registerChannelManifest({
      channel_type: 'signal',
      image: 'ghcr.io/kubeclaw/channel-signal:1',
      sidecar: { ...VALID_SIDECAR, runAsUser: 101 },
      registered_by: 'admin',
    });
    expect(r.ok).toBe(true);
    const list = listChannelManifestOverrides();
    expect(list[0].sidecar?.runAsUser).toBe(101);
  });

  it('rejects sidecar.runAsUser=0 (must be > 0)', () => {
    const r = registerChannelManifest({
      channel_type: 'signal',
      image: 'ghcr.io/kubeclaw/channel-signal:1',
      sidecar: { ...VALID_SIDECAR, runAsUser: 0 },
      registered_by: 'admin',
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toMatch(/runAsUser/i);
  });

  it('rejects sidecar.runAsUser=-1 (negative)', () => {
    const r = registerChannelManifest({
      channel_type: 'signal',
      image: 'ghcr.io/kubeclaw/channel-signal:1',
      sidecar: { ...VALID_SIDECAR, runAsUser: -1 },
      registered_by: 'admin',
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toMatch(/runAsUser/i);
  });

  it('accepts sidecar without runAsUser (omitted is valid — lets image USER apply)', () => {
    const r = registerChannelManifest({
      channel_type: 'signal',
      image: 'ghcr.io/kubeclaw/channel-signal:1',
      sidecar: VALID_SIDECAR, // no runAsUser
      registered_by: 'admin',
    });
    expect(r.ok).toBe(true);
    const list = listChannelManifestOverrides();
    expect(list[0].sidecar?.runAsUser).toBeUndefined();
  });
});

describe('registerChannelManifest capabilities', () => {
  beforeEach(async () => {
    await _initTestDatabase();
    __resetDbForTest();
  });

  it('round-trips capabilities through register and list', () => {
    const r = registerChannelManifest({
      channel_type: 'irc',
      image: IMAGE,
      capabilities: { typing: true, groupSync: false },
      registered_by: 'admin',
    });
    expect(r.ok).toBe(true);
    const list = listChannelManifestOverrides();
    expect(list).toHaveLength(1);
    expect(list[0].capabilities).toEqual({ typing: true, groupSync: false });
  });

  it('omits capabilities from the listed row when not provided', () => {
    registerChannelManifest({
      channel_type: 'irc',
      image: IMAGE,
      registered_by: 'admin',
    });
    const list = listChannelManifestOverrides();
    expect(list[0].capabilities).toBeUndefined();
  });

  it('rejects an unknown capability key', () => {
    const r = registerChannelManifest({
      channel_type: 'irc',
      image: IMAGE,
      capabilities: { typing: true, notARealFlag: true } as never,
      registered_by: 'admin',
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toMatch(/unknown key/i);
    expect(listChannelManifestOverrides()).toHaveLength(0);
  });

  it('rejects a non-boolean capability value', () => {
    const r = registerChannelManifest({
      channel_type: 'irc',
      image: IMAGE,
      capabilities: { typing: 'yes' } as never,
      registered_by: 'admin',
    });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error).toMatch(/must be a boolean/i);
  });
});

describe('listChannelManifestOverrides', () => {
  beforeEach(async () => {
    await _initTestDatabase();
    __resetDbForTest();
  });

  it('returns empty array when no overrides registered', () => {
    expect(listChannelManifestOverrides()).toEqual([]);
  });

  it('returns all overrides ordered by channel_type', () => {
    registerChannelManifest({
      channel_type: 'telegram',
      image: 'ghcr.io/kubeclaw/channel-telegram:1',
      registered_by: 'admin',
    });
    registerChannelManifest({
      channel_type: 'slack',
      image: 'ghcr.io/kubeclaw/channel-slack:1',
      registered_by: 'admin',
    });
    const list = listChannelManifestOverrides();
    expect(list).toHaveLength(2);
    expect(list[0].channel_type).toBe('slack');
    expect(list[1].channel_type).toBe('telegram');
  });
});

describe('registerChannelManifest — reconcile is awaitable', () => {
  beforeEach(async () => {
    await _initTestDatabase();
    __resetDbForTest();
  });

  it('returns a `reconciled` promise that settles only after the reconcile runs', async () => {
    let settled = false;
    const reconcile = vi.fn(
      () =>
        new Promise<void>((resolve) =>
          setTimeout(() => {
            settled = true;
            resolve();
          }, 20),
        ),
    );
    const r = registerChannelManifest(
      { channel_type: 'slack', image: IMAGE, registered_by: 'admin' },
      reconcile,
    );
    expect(r.ok).toBe(true);
    if (!r.ok) return;
    // The tool handler awaits this before reporting success (LIVE_TEST_PROGRESS
    // cause 39: a ConfigMap read right after the tool returned saw the old value).
    expect(settled).toBe(false);
    await r.reconciled;
    expect(settled).toBe(true);
    expect(reconcile).toHaveBeenCalledOnce();
  });
});

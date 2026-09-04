import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { mkdtempSync, writeFileSync, rmSync } from 'fs';
import { execSync } from 'child_process';
import { tmpdir } from 'os';
import { join } from 'path';
import {
  mergeManifests,
  ChannelManifestReconciler,
  loadBaselineFromDisk,
  renderChannelManifestConfigMapData,
} from './reconciler.js';
import type { ChannelManifestEntry } from './reconciler.js';
import { _initTestDatabase, __resetDbForTest } from '../db.js';
import { registerChannelManifest } from '../skills/orchestrator/channel-manifest-registry.js';

// Helper to make a baseline entry
function makeBaseline(
  channelType: string,
  image = 'ghcr.io/kubeclaw/channel-runtime:1.0.0',
): ChannelManifestEntry {
  return {
    channel_type: channelType,
    image,
    jid_prefix: `${channelType}:`,
    source: 'helm-baseline',
    registered_at: '2026-01-01T00:00:00.000Z',
    registered_by: 'helm',
  };
}

describe('mergeManifests', () => {
  it('admin override wins on channel_type collision', () => {
    const baseline = [
      makeBaseline('telegram', 'ghcr.io/kubeclaw/channel-telegram:1.0.0'),
    ];
    const overrides: ChannelManifestEntry[] = [
      {
        channel_type: 'telegram',
        image: 'ghcr.io/kubeclaw/channel-telegram:2.0.0',
        jid_prefix: 'telegram:',
        source: 'admin-registered',
        registered_at: '2026-06-01T00:00:00.000Z',
        registered_by: 'admin',
      },
    ];
    const merged = mergeManifests(baseline, overrides);
    expect(merged).toHaveLength(1);
    expect(merged[0].image).toBe('ghcr.io/kubeclaw/channel-telegram:2.0.0');
    expect(merged[0].source).toBe('admin-registered');
  });

  it('keeps baseline-only and override-only entries', () => {
    const baseline = [makeBaseline('telegram'), makeBaseline('discord')];
    const overrides: ChannelManifestEntry[] = [
      {
        channel_type: 'slack',
        image: 'ghcr.io/kubeclaw/channel-slack:1.0.0',
        jid_prefix: 'slack:',
        source: 'admin-registered',
        registered_at: '2026-06-01T00:00:00.000Z',
        registered_by: 'admin',
      },
    ];
    const merged = mergeManifests(baseline, overrides);
    expect(merged.map((e) => e.channel_type).sort()).toEqual([
      'discord',
      'slack',
      'telegram',
    ]);
  });

  it('returns empty when both inputs are empty', () => {
    expect(mergeManifests([], [])).toEqual([]);
  });

  it('returns sorted output by channel_type', () => {
    const merged = mergeManifests(
      [makeBaseline('telegram'), makeBaseline('discord')],
      [],
    );
    expect(merged.map((e) => e.channel_type)).toEqual(['discord', 'telegram']);
  });
});

describe('loadBaselineFromDisk', () => {
  let dir: string;

  beforeEach(() => {
    dir = mkdtempSync(join(tmpdir(), 'chman-baseline-'));
  });
  afterEach(() => {
    rmSync(dir, { recursive: true, force: true });
  });

  function writeBaselineFile(
    channelType: string,
    content: Record<string, unknown> = {
      image: 'ghcr.io/kubeclaw/channel-http-echo:1.0.0',
    },
  ): void {
    writeFileSync(join(dir, `${channelType}.json`), JSON.stringify(content));
  }

  it('returns [] when the directory does not exist', () => {
    expect(loadBaselineFromDisk(join(dir, 'missing'))).toEqual([]);
  });

  it('loads one helm-baseline entry per JSON file, carrying the image', () => {
    writeBaselineFile('http-echo');
    const entries = loadBaselineFromDisk(dir);
    expect(entries).toHaveLength(1);
    const e = entries[0];
    expect(e.channel_type).toBe('http-echo');
    expect(e.source).toBe('helm-baseline');
    expect(e.image).toBe('ghcr.io/kubeclaw/channel-http-echo:1.0.0');
    // jid_prefix defaults to `${channel_type}:` when the file omits it.
    expect(e.jid_prefix).toBe('http-echo:');
  });

  it('honours an explicit jidPrefix in the baseline file', () => {
    writeBaselineFile('irc', {
      image: 'ghcr.io/kubeclaw/channel-irc:1.0.0',
      jidPrefix: 'irc:',
      httpPort: 4080,
    });
    const entries = loadBaselineFromDisk(dir);
    expect(entries[0].jid_prefix).toBe('irc:');
    expect(entries[0].httpPort).toBe(4080);
  });

  it('skips unparseable files and keeps valid ones', () => {
    writeBaselineFile('http-echo');
    writeFileSync(join(dir, 'broken.json'), '{ not valid json');
    const entries = loadBaselineFromDisk(dir);
    expect(entries.map((e) => e.channel_type)).toEqual(['http-echo']);
  });
});

describe('startup reconcile from disk baseline', () => {
  let dir: string;

  beforeEach(async () => {
    await _initTestDatabase();
    __resetDbForTest();
    dir = mkdtempSync(join(tmpdir(), 'chman-startup-'));
  });
  afterEach(() => {
    rmSync(dir, { recursive: true, force: true });
  });

  it('populates the ConfigMap from a disk baseline even with no admin overrides', async () => {
    // Regression for the empty kubeclaw-channel-manifests ConfigMap: a fresh
    // install has a populated Helm baseline on disk but zero SQLite overrides.
    // The startup reconcile must still render the baseline channel so pod
    // specs can find their image.
    writeFileSync(
      join(dir, 'http-echo.json'),
      JSON.stringify({ image: 'ghcr.io/kubeclaw/channel-http-echo:1.0.0' }),
    );
    const apply = vi.fn().mockResolvedValue(undefined);
    const r = new ChannelManifestReconciler({
      baselineLoader: () => loadBaselineFromDisk(dir),
      configMapApply: apply,
    });
    await r.apply();
    expect(apply).toHaveBeenCalledOnce();
    const parsed = JSON.parse(apply.mock.calls[0][0]) as {
      manifests: Array<{ channel_type: string; image?: string }>;
    };
    expect(parsed.manifests).toHaveLength(1);
    expect(parsed.manifests[0].channel_type).toBe('http-echo');
    expect(parsed.manifests[0].image).toBe(
      'ghcr.io/kubeclaw/channel-http-echo:1.0.0',
    );
  });
});

describe('ChannelManifestReconciler.apply', () => {
  beforeEach(async () => {
    await _initTestDatabase();
    __resetDbForTest();
  });

  it('calls configMapApply with merged entries JSON', async () => {
    registerChannelManifest({
      channel_type: 'slack',
      image: 'ghcr.io/kubeclaw/channel-slack:1.0.0',
      registered_by: 'admin',
    });
    const apply = vi.fn().mockResolvedValue(undefined);
    const r = new ChannelManifestReconciler({
      baselineLoader: () => [makeBaseline('telegram')],
      configMapApply: apply,
    });
    await r.apply();
    expect(apply).toHaveBeenCalledOnce();
    const arg: string = apply.mock.calls[0][0];
    const parsed = JSON.parse(arg) as {
      manifests: Array<{ channel_type: string }>;
    };
    const types = parsed.manifests.map((e) => e.channel_type).sort();
    expect(types).toEqual(['slack', 'telegram']);
  });

  it('admin override wins on collision in reconcile output', async () => {
    registerChannelManifest({
      channel_type: 'telegram',
      image: 'ghcr.io/kubeclaw/channel-telegram:2.0.0',
      registered_by: 'admin',
    });
    const apply = vi.fn().mockResolvedValue(undefined);
    const r = new ChannelManifestReconciler({
      baselineLoader: () => [
        makeBaseline('telegram', 'ghcr.io/kubeclaw/channel-telegram:1.0.0'),
      ],
      configMapApply: apply,
    });
    await r.apply();
    const parsed = JSON.parse(apply.mock.calls[0][0]) as {
      manifests: Array<{ channel_type: string; source: string; image: string }>;
    };
    const telegram = parsed.manifests.find(
      (e) => e.channel_type === 'telegram',
    );
    expect(telegram?.source).toBe('admin-registered');
    expect(telegram?.image).toBe('ghcr.io/kubeclaw/channel-telegram:2.0.0');
  });

  it('increments generation on each successful apply', async () => {
    const apply = vi.fn().mockResolvedValue(undefined);
    const r = new ChannelManifestReconciler({
      baselineLoader: () => [],
      configMapApply: apply,
    });
    await r.apply();
    await r.apply();
    const gen1 = JSON.parse(apply.mock.calls[0][0]).generation;
    const gen2 = JSON.parse(apply.mock.calls[1][0]).generation;
    expect(gen2).toBeGreaterThan(gen1);
  });

  it('does not bump generation when configMapApply throws', async () => {
    const apply = vi
      .fn()
      .mockRejectedValueOnce(new Error('k8s error'))
      .mockResolvedValue(undefined);
    const r = new ChannelManifestReconciler({
      baselineLoader: () => [],
      configMapApply: apply,
    });
    await expect(r.apply()).rejects.toThrow('k8s error');
    await r.apply();
    // second call should have generation=1 (not 2) because first failed
    const gen = JSON.parse(apply.mock.calls[1][0]).generation;
    expect(gen).toBe(1);
  });

  it('serializes concurrent apply calls', async () => {
    const resolveFns: Array<() => void> = [];
    const apply = vi
      .fn()
      .mockImplementation(
        () => new Promise<void>((resolve) => resolveFns.push(resolve)),
      );
    const r = new ChannelManifestReconciler({
      baselineLoader: () => [],
      configMapApply: apply,
    });

    registerChannelManifest({
      channel_type: 'telegram',
      image: 'ghcr.io/kubeclaw/channel-telegram:1.0.0',
      registered_by: 'admin',
    });
    const p1 = r.apply();
    await Promise.resolve();

    registerChannelManifest({
      channel_type: 'slack',
      image: 'ghcr.io/kubeclaw/channel-slack:1.0.0',
      registered_by: 'admin',
    });
    const p2 = r.apply();

    resolveFns[0]!();
    await p1;
    resolveFns[1]!();
    await p2;

    const secondPayload = JSON.parse(apply.mock.calls[1][0]) as {
      manifests: Array<{ channel_type: string }>;
    };
    const types = secondPayload.manifests.map((e) => e.channel_type).sort();
    expect(types).toEqual(['slack', 'telegram']);
  });
});

describe('httpPort and sidecar in mergeManifests and render', () => {
  beforeEach(async () => {
    await _initTestDatabase();
    __resetDbForTest();
  });

  it('baseline entry with httpPort 4080 survives merge+render into ConfigMap', async () => {
    const baselineWithHttpPort: ChannelManifestEntry = {
      ...makeBaseline('telegram'),
      httpPort: 4080,
    };
    const apply = vi.fn().mockResolvedValue(undefined);
    const r = new ChannelManifestReconciler({
      baselineLoader: () => [baselineWithHttpPort],
      configMapApply: apply,
    });
    await r.apply();
    expect(apply).toHaveBeenCalledOnce();
    const parsed = JSON.parse(apply.mock.calls[0][0]) as {
      manifests: Array<{ channel_type: string; httpPort?: number }>;
    };
    expect(parsed.manifests).toHaveLength(1);
    expect(parsed.manifests[0].httpPort).toBe(4080);
  });

  it('baseline entry without httpPort renders with NO httpPort key', async () => {
    const apply = vi.fn().mockResolvedValue(undefined);
    const r = new ChannelManifestReconciler({
      baselineLoader: () => [makeBaseline('telegram')],
      configMapApply: apply,
    });
    await r.apply();
    const parsed = JSON.parse(apply.mock.calls[0][0]) as {
      manifests: Array<{ channel_type: string; httpPort?: number }>;
    };
    expect(
      Object.prototype.hasOwnProperty.call(parsed.manifests[0], 'httpPort'),
    ).toBe(false);
  });
});

describe('renderChannelManifestConfigMapData', () => {
  it('renders image and jidPrefix into each per-type ConfigMap value', () => {
    const data = renderChannelManifestConfigMapData([
      {
        channel_type: 'irc',
        image: 'ghcr.io/kubeclaw/channel-irc:1.0.0',
        jid_prefix: 'irc:',
      },
    ]);
    expect(data['irc.json']).toBeDefined();
    const parsed = JSON.parse(data['irc.json']) as {
      image: string;
      jidPrefix: string;
    };
    expect(parsed.image).toBe('ghcr.io/kubeclaw/channel-irc:1.0.0');
    expect(parsed.jidPrefix).toBe('irc:');
  });

  it('skips entries missing an image', () => {
    const data = renderChannelManifestConfigMapData([
      { channel_type: 'broken', image: '', jid_prefix: 'broken:' },
    ]);
    expect(data['broken.json']).toBeUndefined();
  });

  it('includes httpPort in per-type ConfigMap value when present', () => {
    const data = renderChannelManifestConfigMapData([
      {
        channel_type: 'irc',
        image: 'ghcr.io/kubeclaw/channel-irc:1.0.0',
        jid_prefix: 'irc:',
        httpPort: 4080,
      },
    ]);
    const parsed = JSON.parse(data['irc.json']) as { httpPort?: number };
    expect(parsed.httpPort).toBe(4080);
  });

  it('omits httpPort key entirely when not set (no default)', () => {
    const data = renderChannelManifestConfigMapData([
      {
        channel_type: 'http-echo',
        image: 'ghcr.io/kubeclaw/channel-http-echo:1.0.0',
        jid_prefix: 'http-echo:',
      },
    ]);
    expect(
      Object.prototype.hasOwnProperty.call(
        JSON.parse(data['http-echo.json']),
        'httpPort',
      ),
    ).toBe(false);
  });

  it('includes sidecar in per-type ConfigMap value when present', () => {
    const sidecar = {
      image: 'bbernhard/signal-cli-rest-api:0.93',
      port: 8080,
      sessionMountPath: '/home/signal-api/.local/share/signal-cli',
      sessionStorageGi: 2,
    };
    const data = renderChannelManifestConfigMapData([
      {
        channel_type: 'signal',
        image: 'ghcr.io/kubeclaw/channel-signal:1.0.0',
        jid_prefix: 'signal:',
        sidecar,
      },
    ]);
    const parsed = JSON.parse(data['signal.json']) as {
      sidecar?: typeof sidecar;
    };
    expect(parsed.sidecar).toEqual(sidecar);
  });

  it('includes capabilities in per-type ConfigMap value when present', () => {
    const data = renderChannelManifestConfigMapData([
      {
        channel_type: 'irc',
        image: 'ghcr.io/kubeclaw/channel-irc:1.0.0',
        jid_prefix: 'irc:',
        capabilities: { typing: true },
      },
    ]);
    const parsed = JSON.parse(data['irc.json']) as {
      capabilities?: { typing?: boolean };
    };
    expect(parsed.capabilities).toEqual({ typing: true });
  });

  it('omits capabilities key entirely when not set', () => {
    const data = renderChannelManifestConfigMapData([
      {
        channel_type: 'irc',
        image: 'ghcr.io/kubeclaw/channel-irc:1.0.0',
        jid_prefix: 'irc:',
      },
    ]);
    expect(
      Object.prototype.hasOwnProperty.call(
        JSON.parse(data['irc.json']),
        'capabilities',
      ),
    ).toBe(false);
  });
});

// ── Helm-render integration test for image-based channel manifests ──────────
describe('helm-render: channelManifests (image-based)', () => {
  it('renders <type>.json in the channel-manifests-baseline ConfigMap from --set overrides', () => {
    const rendered = execSync(
      'helm template kubeclaw helm/kubeclaw --set channelManifests.irc.image=ghcr.io/kubeclaw/channel-irc:1.0.0 --set channelManifests.irc.httpPort=4080',
      { cwd: process.cwd(), encoding: 'utf8' },
    );
    expect(rendered).toContain('irc.json');
    expect(rendered).toContain('"image":"ghcr.io/kubeclaw/channel-irc:1.0.0"');
    expect(rendered).toContain('"jidPrefix":"irc:"');
    expect(rendered).toContain('"httpPort":4080');
  });

  it('renders no channel manifest baseline entries when channelManifests is unset (default {})', () => {
    const rendered = execSync('helm template kubeclaw helm/kubeclaw', {
      cwd: process.cwd(),
      encoding: 'utf8',
    });
    expect(rendered).toContain('kubeclaw-channel-manifests-baseline');
  });

  it('passes channelManifests.<type>.capabilities through to the rendered ConfigMap', () => {
    const rendered = execSync(
      'helm template kubeclaw helm/kubeclaw ' +
        '--set channelManifests.irc.image=ghcr.io/kubeclaw/channel-irc:1.0.0 ' +
        `--set-json 'channelManifests.irc.capabilities={"typing":true}'`,
      { cwd: process.cwd(), encoding: 'utf8' },
    );
    expect(rendered).toContain('"capabilities":{"typing":true}');
  });
});

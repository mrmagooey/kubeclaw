import { describe, it, expect } from 'vitest';
import { buildChannelDeployment } from './channel-deploy.js';

const manifest = {
  channel_type: 'irc',
  image: 'ghcr.io/kubeclaw/channel-irc:1',
  jid_prefix: 'irc:',
  source: 'admin-registered' as const,
  registered_at: '',
  registered_by: 'admin',
  httpPort: 4080,
};

describe('buildChannelDeployment', () => {
  const d = buildChannelDeployment({
    instanceName: 'irc-main',
    manifest,
    namespace: 'kubeclaw',
    version: '1.2.10',
  });
  const c = d.spec!.template.spec!.containers[0];
  it('uses the manifest image and no command override', () => {
    expect(c.image).toBe('ghcr.io/kubeclaw/channel-irc:1');
    expect(c.command).toBeUndefined();
  });
  it('has no init containers and no runtime or channel-src volumes', () => {
    expect(d.spec!.template.spec!.initContainers ?? []).toHaveLength(0);
    const names = (d.spec!.template.spec!.volumes ?? []).map((v) => v.name);
    expect(names).not.toContain('runtime');
    expect(names).not.toContain('channel-src');
    expect(names).toEqual(
      expect.arrayContaining([
        'groups',
        'store',
        'sessions',
        'specialists-catalog',
        'tools-catalog',
      ]),
    );
  });
  it('injects the channel env contract', () => {
    const env = Object.fromEntries(
      (c.env ?? []).map((e) => [e.name, e.value ?? 'secretRef']),
    );
    expect(env).toMatchObject({
      KUBECLAW_CHANNEL: 'irc-main',
      KUBECLAW_CHANNEL_TYPE: 'irc',
      KUBECLAW_MODE: 'channel',
      REDIS_USERNAME: 'channel',
    });
    expect(env.REDIS_ADMIN_PASSWORD).toBe('secretRef');
    expect(c.envFrom?.[0].secretRef?.name).toBe(
      'kubeclaw-channel-irc-main-credentials',
    );
  });
  it('exposes http and health ports with probes when httpPort is set', () => {
    expect(c.ports?.map((p) => p.name)).toEqual(['http', 'health']);
    expect(c.readinessProbe?.httpGet?.path).toBe('/readyz');
    expect(c.livenessProbe?.httpGet?.path).toBe('/liveness');
  });
  it('sets a non-root security context on the channel container', () => {
    expect(c.securityContext).toMatchObject({
      runAsUser: 1000,
      runAsGroup: 1000,
      allowPrivilegeEscalation: false,
      capabilities: { drop: ['ALL'] },
    });
  });
  it('adds the sidecar container when the manifest has one', () => {
    const d2 = buildChannelDeployment({
      instanceName: 's',
      namespace: 'kubeclaw',
      version: '1',
      manifest: {
        ...manifest,
        channel_type: 'signal',
        sidecar: {
          image: 'bbernhard/signal-cli-rest-api:0.80',
          port: 8080,
          sessionMountPath: '/home/.local/share/signal-cli',
          sessionStorageGi: 1,
        },
      },
    });
    expect(d2.spec!.template.spec!.containers.map((x) => x.name)).toEqual([
      'channel',
      'signal-backend',
    ]);
  });
});

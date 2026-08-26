import { describe, it, expect } from 'vitest';
import {
  sidecarContainerSpec,
  sidecarVolumes,
  sidecarVolumeMounts,
} from './sidecar-spec.js';

describe('sidecarContainerSpec', () => {
  it('mounts envoy config and broker token', () => {
    const c = sidecarContainerSpec({
      image: 'envoyproxy/envoy:v1.31',
      port: 8443,
    });
    const names = (c.volumeMounts ?? []).map((m) => m.name);
    expect(names).toContain('envoy-config');
    expect(names).toContain('broker-token');
  });

  it('runs envoy with the config path', () => {
    const c = sidecarContainerSpec({
      image: 'envoyproxy/envoy:v1.31',
      port: 8443,
    });
    expect(c.args).toEqual(['-c', '/etc/envoy/envoy.yaml']);
  });

  it('does not mount anything over /etc/ssl/certs — envoy.yaml trusted_ca lives there', () => {
    const mounts = sidecarVolumeMounts();
    expect(mounts.map((m) => m.mountPath)).not.toContain('/etc/ssl/certs');
  });

  it('does not mount the private egress CA into the sidecar (envoy never reads it)', () => {
    expect(sidecarVolumeMounts().map((m) => m.name)).not.toContain('egress-ca');
  });
});

describe('sidecarVolumes', () => {
  it('projects a broker-audience SA token', () => {
    const vols = sidecarVolumes();
    const tok = vols.find((v) => v.name === 'broker-token');
    const sources = (tok as any).projected.sources;
    expect(sources[0].serviceAccountToken.audience).toBe(
      'kubeclaw-credential-broker',
    );
  });
});

describe('volume / mount parity', () => {
  it('every volume has a matching sidecar mount, except egress-ca which is pod-level only (mounted into the workload container, not the sidecar)', () => {
    const volumeNames = new Set(sidecarVolumes().map((v) => v.name));
    const mountNames = new Set(sidecarVolumeMounts().map((m) => m.name));
    volumeNames.delete('egress-ca');
    expect(volumeNames).toEqual(mountNames);
  });
});

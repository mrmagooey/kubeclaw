import { describe, it, expect, afterEach } from 'vitest';
import { parseAllDocuments } from 'yaml';
import { renderDeploymentAndService } from './common.js';
import type { CommonRenderArgs } from './common.js';

function service(yaml: string) {
  return parseAllDocuments(yaml)
    .map((d) => d.toJSON())
    .find((d) => d.kind === 'Service');
}

const base: CommonRenderArgs = {
  name: 'kubeclaw-cap-t',
  namespace: 'kubeclaw',
  component: 'capability-test',
  image: 'busybox:latest',
  port: 8080,
};

function deployment(yaml: string) {
  return parseAllDocuments(yaml)
    .map((d) => d.toJSON())
    .find((d) => d.kind === 'Deployment');
}
function container(yaml: string) {
  return deployment(yaml).spec.template.spec.containers[0];
}

function podSpec(yaml: string) {
  return deployment(yaml).spec.template.spec;
}

describe('renderDeploymentAndService probes', () => {
  it('defaults to a tcpSocket probe on a bare spec (no probe, no healthPath) — matches the deleted capability-pods.yaml', () => {
    const c = container(renderDeploymentAndService(base));
    expect(c.readinessProbe.tcpSocket.port).toBe(8080);
    expect(c.livenessProbe.tcpSocket.port).toBe(8080);
    expect(c.readinessProbe.httpGet).toBeUndefined();
    expect(c.readinessProbe.initialDelaySeconds).toBe(5);
    expect(c.livenessProbe.initialDelaySeconds).toBe(15);
    expect(c.startupProbe).toBeUndefined();
  });

  it('derives the httpGet path from healthPath when probe is absent', () => {
    const c = container(
      renderDeploymentAndService({ ...base, healthPath: '/healthz' }),
    );
    expect(c.readinessProbe.httpGet.path).toBe('/healthz');
    expect(c.livenessProbe.httpGet.path).toBe('/healthz');
  });

  it('renders an httpGet probe on /health when probe.type is explicitly http (no path)', () => {
    const c = container(
      renderDeploymentAndService({
        ...base,
        probe: { type: 'http' },
      }),
    );
    expect(c.readinessProbe.httpGet.path).toBe('/health');
    expect(c.readinessProbe.httpGet.port).toBe(8080);
    expect(c.readinessProbe.tcpSocket).toBeUndefined();
  });

  it('renders a tcpSocket probe when type is tcp', () => {
    const c = container(
      renderDeploymentAndService({
        ...base,
        probe: { type: 'tcp', port: 5432 },
      }),
    );
    expect(c.readinessProbe.tcpSocket.port).toBe(5432);
    expect(c.livenessProbe.tcpSocket.port).toBe(5432);
    expect(c.readinessProbe.httpGet).toBeUndefined();
  });

  it('applies timing overrides to both readiness and liveness', () => {
    const c = container(
      renderDeploymentAndService({
        ...base,
        probe: {
          initialDelaySeconds: 7,
          periodSeconds: 20,
          failureThreshold: 4,
          timeoutSeconds: 3,
        },
      }),
    );
    expect(c.readinessProbe.initialDelaySeconds).toBe(7);
    expect(c.livenessProbe.initialDelaySeconds).toBe(7);
    expect(c.readinessProbe.failureThreshold).toBe(4);
    expect(c.livenessProbe.timeoutSeconds).toBe(3);
  });

  it('renders a startupProbe when startup is set', () => {
    const c = container(
      renderDeploymentAndService({
        ...base,
        probe: { startup: { failureThreshold: 60, periodSeconds: 5 } },
      }),
    );
    expect(c.startupProbe.failureThreshold).toBe(60);
    expect(c.startupProbe.periodSeconds).toBe(5);
    expect(c.startupProbe.httpGet.path).toBe('/health');
  });
});

describe('renderDeploymentAndService scheduling/security/gpu', () => {
  it('omits scheduling and gpu by default, but always sets the pod-level seccompProfile', () => {
    const ps = podSpec(renderDeploymentAndService(base));
    expect(ps.nodeSelector).toBeUndefined();
    expect(ps.tolerations).toBeUndefined();
    expect(ps.runtimeClassName).toBeUndefined();
    // Matches capability-pods.yaml:30-32 — every capability pod gets a
    // RuntimeDefault seccomp profile regardless of podSecurity overrides.
    expect(ps.securityContext).toEqual({
      seccompProfile: { type: 'RuntimeDefault' },
    });
    const c = ps.containers[0];
    expect(c.securityContext).toEqual({
      runAsUser: 1000,
      runAsGroup: 1000,
      runAsNonRoot: true,
      allowPrivilegeEscalation: false,
    });
    expect(c.resources.requests['nvidia.com/gpu']).toBeUndefined();
  });

  it('defaults resources to values.yaml capabilityPod.resources (256Mi/100m req, 512Mi/500m limit)', () => {
    const c = podSpec(renderDeploymentAndService(base)).containers[0];
    expect(c.resources).toEqual({
      requests: { memory: '256Mi', cpu: '100m' },
      limits: { memory: '512Mi', cpu: '500m' },
    });
  });

  it('honours CAPABILITY_POD_RESOURCES_VALUES (operator override of the default) — C2 fix', async () => {
    const original = process.env.CAPABILITY_POD_RESOURCES_VALUES;
    process.env.CAPABILITY_POD_RESOURCES_VALUES = JSON.stringify({
      requests: { memory: '1Gi', cpu: '250m' },
      limits: { memory: '2Gi', cpu: '750m' },
    });
    vi.resetModules();
    try {
      const { renderDeploymentAndService: render } =
        await import('./common.js');
      const c = podSpec(render(base)).containers[0];
      expect(c.resources).toEqual({
        requests: { memory: '1Gi', cpu: '250m' },
        limits: { memory: '2Gi', cpu: '750m' },
      });
    } finally {
      if (original === undefined)
        delete process.env.CAPABILITY_POD_RESOURCES_VALUES;
      else process.env.CAPABILITY_POD_RESOURCES_VALUES = original;
      vi.resetModules();
    }
  });

  it('falls back to values.yaml defaults when CAPABILITY_POD_RESOURCES_VALUES is unparseable JSON', async () => {
    const original = process.env.CAPABILITY_POD_RESOURCES_VALUES;
    process.env.CAPABILITY_POD_RESOURCES_VALUES = '{not json';
    vi.resetModules();
    try {
      const { renderDeploymentAndService: render } =
        await import('./common.js');
      const c = podSpec(render(base)).containers[0];
      expect(c.resources).toEqual({
        requests: { memory: '256Mi', cpu: '100m' },
        limits: { memory: '512Mi', cpu: '500m' },
      });
    } finally {
      if (original === undefined)
        delete process.env.CAPABILITY_POD_RESOURCES_VALUES;
      else process.env.CAPABILITY_POD_RESOURCES_VALUES = original;
      vi.resetModules();
    }
  });

  it('renders gpu into requests and limits', () => {
    const c = podSpec(
      renderDeploymentAndService({ ...base, resources: { gpu: 2 } }),
    ).containers[0];
    expect(c.resources.requests['nvidia.com/gpu']).toBe(2);
    expect(c.resources.limits['nvidia.com/gpu']).toBe(2);
  });

  it('renders nodeSelector, tolerations, and runtimeClassName', () => {
    const ps = podSpec(
      renderDeploymentAndService({
        ...base,
        scheduling: {
          nodeSelector: { 'nvidia.com/gpu.present': 'true' },
          tolerations: [
            { key: 'nvidia.com/gpu', operator: 'Exists', effect: 'NoSchedule' },
          ],
          runtimeClassName: 'nvidia',
        },
      }),
    );
    expect(ps.nodeSelector['nvidia.com/gpu.present']).toBe('true');
    expect(ps.tolerations[0]).toEqual({
      key: 'nvidia.com/gpu',
      operator: 'Exists',
      effect: 'NoSchedule',
    });
    expect(ps.runtimeClassName).toBe('nvidia');
  });

  it('renders pod fsGroup alongside the always-on seccompProfile, and overrides container security context', () => {
    const ps = podSpec(
      renderDeploymentAndService({
        ...base,
        podSecurity: {
          fsGroup: 999,
          runAsUser: 999,
          runAsGroup: 999,
          runAsNonRoot: false,
        },
      }),
    );
    expect(ps.securityContext).toEqual({
      seccompProfile: { type: 'RuntimeDefault' },
      fsGroup: 999,
    });
    expect(ps.containers[0].securityContext).toEqual({
      runAsUser: 999,
      runAsGroup: 999,
      runAsNonRoot: false,
      allowPrivilegeEscalation: false,
    });
  });
});

describe('renderDeploymentAndService — capability label + service account (parity with capability-pods.yaml)', () => {
  it('labels the pod template with kubeclaw/capability for NetworkPolicy selection', () => {
    const dep = deployment(
      renderDeploymentAndService({ ...base, capabilityName: 'probe' }),
    );
    expect(dep.spec.template.metadata.labels['kubeclaw/capability']).toBe(
      'probe',
    );
  });

  it('omits the kubeclaw/capability label when capabilityName is not given', () => {
    const dep = deployment(renderDeploymentAndService(base));
    expect(
      dep.spec.template.metadata.labels['kubeclaw/capability'],
    ).toBeUndefined();
  });

  it('does not set serviceAccountName when injection is off (default test env)', () => {
    const ps = podSpec(
      renderDeploymentAndService({ ...base, capabilityName: 'probe' }),
    );
    expect(ps.serviceAccountName).toBeUndefined();
    expect(ps.automountServiceAccountToken).toBe(false);
  });

  describe('with credential injection active', () => {
    const original = process.env.CREDENTIAL_INJECTION_MODE;
    afterEach(() => {
      if (original === undefined) delete process.env.CREDENTIAL_INJECTION_MODE;
      else process.env.CREDENTIAL_INJECTION_MODE = original;
    });

    it('sets serviceAccountName to deploymentName() (kubeclaw-cap-<name>) in sidecar mode — the SA name task C3 will create', () => {
      process.env.CREDENTIAL_INJECTION_MODE = 'sidecar';
      const ps = podSpec(
        renderDeploymentAndService({ ...base, capabilityName: 'probe' }),
      );
      expect(ps.serviceAccountName).toBe(base.name);
    });

    it('sets serviceAccountName in istio mode too (SPIFFE identity, no sidecar container)', () => {
      process.env.CREDENTIAL_INJECTION_MODE = 'istio';
      const ps = podSpec(
        renderDeploymentAndService({ ...base, capabilityName: 'probe' }),
      );
      expect(ps.serviceAccountName).toBe(base.name);
      expect(
        ps.containers.some(
          (c: { name: string }) => c.name === 'credential-sidecar',
        ),
      ).toBe(false);
    });

    it('does not set serviceAccountName for group-scoped capabilities (own credentialing model)', () => {
      process.env.CREDENTIAL_INJECTION_MODE = 'sidecar';
      const ps = podSpec(
        renderDeploymentAndService({
          ...base,
          capabilityName: 'probe',
          scope: 'group',
        }),
      );
      expect(ps.serviceAccountName).toBeUndefined();
    });
  });
});

describe('renderDeploymentAndService — Redis IPC + self-identification env (parity with capability-pods.yaml)', () => {
  it('injects REDIS_URL/REDIS_USERNAME/REDIS_ADMIN_PASSWORD for cluster-scoped capabilities', () => {
    const c = container(renderDeploymentAndService(base));
    expect(c.env).toEqual(
      expect.arrayContaining([
        { name: 'REDIS_URL', value: 'redis://kubeclaw-redis:6379' },
        { name: 'REDIS_USERNAME', value: 'channel' },
      ]),
    );
    const adminPassword = c.env.find(
      (e: { name: string }) => e.name === 'REDIS_ADMIN_PASSWORD',
    );
    expect(adminPassword.valueFrom).toEqual({
      secretKeyRef: { name: 'kubeclaw-redis', key: 'channel-password' },
    });
  });

  it('injects KUBECLAW_CAPABILITY when capabilityName is set', () => {
    const c = container(
      renderDeploymentAndService({ ...base, capabilityName: 'probe' }),
    );
    expect(c.env).toEqual(
      expect.arrayContaining([{ name: 'KUBECLAW_CAPABILITY', value: 'probe' }]),
    );
  });

  it('omits the Redis block for group-scoped capabilities', () => {
    const c = container(
      renderDeploymentAndService({ ...base, scope: 'group' }),
    );
    expect(
      (c.env ?? []).some((e: { name: string }) => e.name === 'REDIS_URL'),
    ).toBe(false);
  });

  it('places operator-supplied env after the fixed Redis/capability block', () => {
    const c = container(
      renderDeploymentAndService({
        ...base,
        capabilityName: 'probe',
        env: { LOG_LEVEL: 'debug' },
      }),
    );
    const names = c.env.map((e: { name: string }) => e.name);
    expect(names.indexOf('LOG_LEVEL')).toBeGreaterThan(
      names.indexOf('KUBECLAW_CAPABILITY'),
    );
  });
});

describe('renderDeploymentAndService — metrics port (parity with capability-pods.yaml)', () => {
  it('exposes a metrics port on the container and Service for cluster-scoped capabilities', () => {
    const yaml = renderDeploymentAndService(base);
    const c = container(yaml);
    expect(c.ports).toEqual(
      expect.arrayContaining([{ containerPort: 9091, name: 'metrics' }]),
    );
    const svc = service(yaml);
    expect(svc.spec.ports).toEqual(
      expect.arrayContaining([
        { name: 'metrics', port: 9091, targetPort: 'metrics', protocol: 'TCP' },
      ]),
    );
  });

  it('omits the metrics port for group-scoped capabilities', () => {
    const c = container(
      renderDeploymentAndService({ ...base, scope: 'group' }),
    );
    expect(c.ports).toEqual([{ containerPort: 8080, name: 'http' }]);
  });

  // Regression: a cluster-scoped Service has two ports (http + metrics). K8s
  // rejects any Service with >1 port unless every port has a unique `name`
  // (422 "spec.ports[0].name: Required value"). The primary port used to be
  // unnamed, which only surfaced once a real cluster-scoped capability (e.g.
  // a Helm-declared `capabilities:` entry) was actually applied to a live
  // API server — `helm template` and unit tests never caught it.
  it('names every Service port so K8s accepts a multi-port Service', () => {
    const svc = service(renderDeploymentAndService(base));
    const names = svc.spec.ports.map((p: { name?: string }) => p.name);
    expect(names).toEqual(['http', 'metrics']);
    expect(new Set(names).size).toBe(names.length);
  });
});

describe('renderDeploymentAndService — credential sidecar (parity with capability-pods.yaml)', () => {
  const original = process.env.CREDENTIAL_INJECTION_MODE;
  afterEach(() => {
    if (original === undefined) delete process.env.CREDENTIAL_INJECTION_MODE;
    else process.env.CREDENTIAL_INJECTION_MODE = original;
  });

  it('adds the Envoy sidecar container + volumes + HTTPS_PROXY env in sidecar mode', () => {
    process.env.CREDENTIAL_INJECTION_MODE = 'sidecar';
    const yaml = renderDeploymentAndService({
      ...base,
      capabilityName: 'probe',
    });
    const ps = podSpec(yaml);
    expect(ps.containers.map((c: { name: string }) => c.name)).toEqual([
      'capability-test',
      'credential-sidecar',
    ]);
    expect(ps.volumes.map((v: { name: string }) => v.name)).toEqual(
      expect.arrayContaining(['envoy-config', 'broker-token']),
    );
    const c = ps.containers[0];
    expect(c.env).toEqual(
      expect.arrayContaining([
        { name: 'HTTPS_PROXY', value: 'http://127.0.0.1:8443' },
      ]),
    );
  });

  it('adds istio base-url overrides but no sidecar container in istio mode', () => {
    process.env.CREDENTIAL_INJECTION_MODE = 'istio';
    const yaml = renderDeploymentAndService({
      ...base,
      capabilityName: 'probe',
    });
    const ps = podSpec(yaml);
    expect(ps.containers).toHaveLength(1);
    expect(ps.containers[0].env).toEqual(
      expect.arrayContaining([
        { name: 'ANTHROPIC_BASE_URL', value: 'http://api.anthropic.com' },
      ]),
    );
  });

  it('adds neither sidecar nor Redis/SA env for group-scoped capabilities even in sidecar mode', () => {
    process.env.CREDENTIAL_INJECTION_MODE = 'sidecar';
    const ps = podSpec(
      renderDeploymentAndService({
        ...base,
        capabilityName: 'probe',
        scope: 'group',
      }),
    );
    expect(ps.containers).toHaveLength(1);
    expect(ps.serviceAccountName).toBeUndefined();
  });

  it('does not add the sidecar in off mode (default test env)', () => {
    const ps = podSpec(
      renderDeploymentAndService({ ...base, capabilityName: 'probe' }),
    );
    expect(ps.containers).toHaveLength(1);
  });
});

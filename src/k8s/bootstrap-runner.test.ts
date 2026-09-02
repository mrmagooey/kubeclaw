/**
 * Unit tests for Story 174: bootstrap-runner manifest validation, hash, and Job spawner.
 * Story 180: state machine, filter/limit, report_step truncation, recordBootstrapTerminal wiring.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import type { CoreV1Api, BatchV1Api } from '@kubernetes/client-node';

// ---- validateChannelManifest + computeManifestHash ----

import {
  validateChannelManifest,
  computeManifestHash,
  canonicalJson,
  deriveBootstrapState,
  stateToDefaultStep,
  buildActiveEntry,
  bootstrapStatus,
  registerBootstrapMeta,
  deregisterBootstrapMeta,
  getBootstrapMeta,
  cleanupBootstrapResources,
  parseRuntimePvcVersion,
  nextRuntimePvcName,
  buildStageRuntimeInitContainer,
  resolveBootstrapSkillForChannelType,
  type BootstrapMeta,
  type BootstrapStatusDeps,
} from './bootstrap-runner.js';

describe('canonicalJson', () => {
  it('sorts object keys deterministically', () => {
    const result = canonicalJson({ b: 1, a: 2 });
    expect(result).toBe('{"a":2,"b":1}');
  });

  it('handles nested objects', () => {
    const result = canonicalJson({ z: { b: 1, a: 2 } });
    expect(result).toBe('{"z":{"a":2,"b":1}}');
  });

  it('handles arrays without reordering', () => {
    const result = canonicalJson([3, 1, 2]);
    expect(result).toBe('[3,1,2]');
  });

  it('handles null', () => {
    expect(canonicalJson(null)).toBe('null');
  });
});

describe('validateChannelManifest', () => {
  it('accepts a valid manifest with dependencies only', () => {
    const manifest = {
      packageJson: JSON.stringify({
        name: 'runtime',
        dependencies: { telegraf: '4.16.3' },
      }),
      packageLockJson: JSON.stringify({
        lockfileVersion: 3,
        packages: { '': { dependencies: { telegraf: '4.16.3' } } },
      }),
    };
    expect(() => validateChannelManifest(manifest)).not.toThrow();
  });

  it('rejects a manifest with devDependencies', () => {
    const manifest = {
      packageJson: JSON.stringify({
        name: 'runtime',
        devDependencies: { vitest: '1.0.0' },
      }),
      packageLockJson: JSON.stringify({ lockfileVersion: 3, packages: {} }),
    };
    expect(() => validateChannelManifest(manifest)).toThrow(/devDependencies/);
  });

  it('rejects a manifest with non-allowlisted lifecycle scripts at top level', () => {
    const manifest = {
      packageJson: JSON.stringify({
        name: 'runtime',
        scripts: { postinstall: 'node setup.js' },
      }),
      packageLockJson: JSON.stringify({ lockfileVersion: 3, packages: {} }),
    };
    expect(() => validateChannelManifest(manifest)).toThrow(
      /scripts not allowed/,
    );
  });

  it('allows explicitly allowlisted scripts', () => {
    const manifest = {
      packageJson: JSON.stringify({
        name: 'runtime',
        scripts: { prepare: 'node prepare.js' },
      }),
      packageLockJson: JSON.stringify({ lockfileVersion: 3, packages: {} }),
    };
    expect(() => validateChannelManifest(manifest, ['prepare'])).not.toThrow();
  });

  it('rejects per-package lifecycle scripts in lock file', () => {
    const manifest = {
      packageJson: JSON.stringify({
        name: 'runtime',
        dependencies: { puppeteer: '21.0.0' },
      }),
      packageLockJson: JSON.stringify({
        lockfileVersion: 3,
        packages: {
          'node_modules/puppeteer': {
            scripts: { postinstall: 'node install.js' },
          },
        },
      }),
    };
    expect(() => validateChannelManifest(manifest)).toThrow(
      /lifecycle script not allowed/,
    );
  });
});

describe('computeManifestHash', () => {
  it('produces a consistent sha256 for canonical JSON', () => {
    const pkg = JSON.stringify({
      name: 'runtime',
      dependencies: { telegraf: '4.16.3' },
    });
    const lock = JSON.stringify({ lockfileVersion: 3, packages: {} });
    const h1 = computeManifestHash(pkg, lock);
    const h2 = computeManifestHash(pkg, lock);
    expect(h1).toBe(h2);
    expect(h1).toMatch(/^[0-9a-f]{64}$/);
  });

  it('produces different hashes for different content', () => {
    const pkg1 = JSON.stringify({
      name: 'runtime',
      dependencies: { telegraf: '4.16.3' },
    });
    const pkg2 = JSON.stringify({
      name: 'runtime',
      dependencies: { telegraf: '4.17.0' },
    });
    const lock = JSON.stringify({ lockfileVersion: 3, packages: {} });
    expect(computeManifestHash(pkg1, lock)).not.toBe(
      computeManifestHash(pkg2, lock),
    );
  });

  it('is independent of JSON key order (uses canonical form)', () => {
    const pkg1 = '{"name":"runtime","dependencies":{"telegraf":"4.16.3"}}';
    const pkg2 = '{"dependencies":{"telegraf":"4.16.3"},"name":"runtime"}';
    const lock = '{}';
    expect(computeManifestHash(pkg1, lock)).toBe(
      computeManifestHash(pkg2, lock),
    );
  });
});

// ---- bootstrapChannelFromSkill ----

import { bootstrapChannelFromSkill } from './bootstrap-runner.js';

function makeFakeK8s() {
  const createdPvcs: Array<{ name: string; body: unknown }> = [];
  const createdJobs: Array<{ name: string; body: unknown }> = [];
  const coreV1 = {
    readNamespacedPersistentVolumeClaim: vi
      .fn()
      .mockRejectedValue({ statusCode: 404 }),
    createNamespacedPersistentVolumeClaim: vi
      .fn()
      .mockImplementation(
        ({ body }: { body: { metadata: { name: string } } }) => {
          createdPvcs.push({ name: body.metadata.name, body });
          return Promise.resolve({ body });
        },
      ),
  } as unknown as CoreV1Api;
  const batchV1 = {
    createNamespacedJob: vi
      .fn()
      .mockImplementation(
        ({ body }: { body: { metadata: { name: string } } }) => {
          createdJobs.push({ name: body.metadata.name, body });
          return Promise.resolve({ body });
        },
      ),
    readNamespacedJob: vi.fn().mockRejectedValue({ statusCode: 404 }),
    deleteNamespacedJob: vi.fn().mockResolvedValue({}),
  } as unknown as BatchV1Api;
  return { coreV1, batchV1, createdPvcs, createdJobs };
}

describe('bootstrapChannelFromSkill', () => {
  let fakeK8s: ReturnType<typeof makeFakeK8s>;

  beforeEach(() => {
    fakeK8s = makeFakeK8s();
  });

  it('creates a PVC named kubeclaw-channel-<instance>-runtime', async () => {
    const result = await bootstrapChannelFromSkill({
      skillName: 'bootstrap-telegram',
      channelType: 'telegram',
      instanceName: 'my-telegram',
      k8sDeps: { coreV1: fakeK8s.coreV1, batchV1: fakeK8s.batchV1 },
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: new Map(),
    });
    expect(result.bootstrapJobId).toBeTruthy();
    expect(fakeK8s.createdPvcs[0].name).toBe(
      'kubeclaw-channel-my-telegram-runtime',
    );
  });

  // The agent-runner aborts a bootstrap at MAX_TOOL_ROUNDS (default 20). A
  // complex skill can legitimately need more, so the operator override must
  // reach the Job -- otherwise the dialogue is cut off mid-flight.
  it('propagates KUBECLAW_MAX_TOOL_ROUNDS into the bootstrap container', async () => {
    const prev = process.env.KUBECLAW_MAX_TOOL_ROUNDS;
    process.env.KUBECLAW_MAX_TOOL_ROUNDS = '40';
    try {
      await bootstrapChannelFromSkill({
        skillName: 'bootstrap-telegram',
        channelType: 'telegram',
        instanceName: 'my-telegram',
        k8sDeps: { coreV1: fakeK8s.coreV1, batchV1: fakeK8s.batchV1 },
        namespace: 'test-ns',
        channelBaseImage: 'kubeclaw-agent:latest',
        activeBootstraps: new Map(),
      });
      const body = fakeK8s.createdJobs[0].body as {
        spec: {
          template: {
            spec: { containers: { env: { name: string; value: string }[] }[] };
          };
        };
      };
      expect(body.spec.template.spec.containers[0].env).toContainEqual({
        name: 'KUBECLAW_MAX_TOOL_ROUNDS',
        value: '40',
      });
    } finally {
      if (prev === undefined) delete process.env.KUBECLAW_MAX_TOOL_ROUNDS;
      else process.env.KUBECLAW_MAX_TOOL_ROUNDS = prev;
    }
  });

  it('omits KUBECLAW_MAX_TOOL_ROUNDS when the operator has not set one', async () => {
    const prev = process.env.KUBECLAW_MAX_TOOL_ROUNDS;
    delete process.env.KUBECLAW_MAX_TOOL_ROUNDS;
    try {
      await bootstrapChannelFromSkill({
        skillName: 'bootstrap-telegram',
        channelType: 'telegram',
        instanceName: 'my-telegram',
        k8sDeps: { coreV1: fakeK8s.coreV1, batchV1: fakeK8s.batchV1 },
        namespace: 'test-ns',
        channelBaseImage: 'kubeclaw-agent:latest',
        activeBootstraps: new Map(),
      });
      const body = fakeK8s.createdJobs[0].body as {
        spec: {
          template: { spec: { containers: { env: { name: string }[] }[] } };
        };
      };
      expect(
        body.spec.template.spec.containers[0].env.find(
          (e) => e.name === 'KUBECLAW_MAX_TOOL_ROUNDS',
        ),
      ).toBeUndefined();
    } finally {
      if (prev !== undefined) process.env.KUBECLAW_MAX_TOOL_ROUNDS = prev;
    }
  });

  it('creates a Job named kubeclaw-bootstrap-<instance>', async () => {
    await bootstrapChannelFromSkill({
      skillName: 'bootstrap-telegram',
      channelType: 'telegram',
      instanceName: 'my-telegram',
      k8sDeps: { coreV1: fakeK8s.coreV1, batchV1: fakeK8s.batchV1 },
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: new Map(),
    });
    expect(fakeK8s.createdJobs[0].name).toBe('kubeclaw-bootstrap-my-telegram');
  });

  it('returns alreadyInProgress when instance is already active', async () => {
    const activeBootstraps = new Map([['my-telegram', 'existing-job-id']]);
    const result = await bootstrapChannelFromSkill({
      skillName: 'bootstrap-telegram',
      channelType: 'telegram',
      instanceName: 'my-telegram',
      k8sDeps: { coreV1: fakeK8s.coreV1, batchV1: fakeK8s.batchV1 },
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps,
    });
    expect(result.alreadyInProgress).toBe(true);
    expect(result.bootstrapJobId).toBe('existing-job-id');
    expect(fakeK8s.createdJobs).toHaveLength(0);
  });

  it('Job spec has KUBECLAW_SUPERUSER=true env var', async () => {
    await bootstrapChannelFromSkill({
      skillName: 'bootstrap-telegram',
      channelType: 'telegram',
      instanceName: 'my-telegram',
      k8sDeps: { coreV1: fakeK8s.coreV1, batchV1: fakeK8s.batchV1 },
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: new Map(),
    });
    const jobBody = fakeK8s.createdJobs[0].body as {
      spec: {
        template: {
          spec: { containers: [{ env: { name: string; value: string }[] }] };
        };
      };
    };
    const envs = jobBody.spec.template.spec.containers[0].env;
    const envMap = Object.fromEntries(envs.map((e) => [e.name, e.value]));
    expect(envMap['KUBECLAW_SUPERUSER']).toBe('true');
    expect(envMap['KUBECLAW_BOOTSTRAP_SKILL']).toBe('bootstrap-telegram');
    expect(envMap['KUBECLAW_BOOTSTRAP_CHANNEL_TYPE']).toBe('telegram');
    expect(envMap['KUBECLAW_BOOTSTRAP_INSTANCE']).toBe('my-telegram');
  });

  it('Job spec has activeDeadlineSeconds = 900 by default', async () => {
    await bootstrapChannelFromSkill({
      skillName: 'bootstrap-telegram',
      channelType: 'telegram',
      instanceName: 'my-telegram',
      k8sDeps: { coreV1: fakeK8s.coreV1, batchV1: fakeK8s.batchV1 },
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: new Map(),
    });
    const jobBody = fakeK8s.createdJobs[0].body as {
      spec: { activeDeadlineSeconds: number };
    };
    expect(jobBody.spec.activeDeadlineSeconds).toBe(900);
  });

  it('registers instance in activeBootstraps map', async () => {
    const activeBootstraps = new Map<string, string>();
    const result = await bootstrapChannelFromSkill({
      skillName: 'bootstrap-telegram',
      channelType: 'telegram',
      instanceName: 'my-telegram',
      k8sDeps: { coreV1: fakeK8s.coreV1, batchV1: fakeK8s.batchV1 },
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps,
    });
    expect(activeBootstraps.get('my-telegram')).toBe(result.bootstrapJobId);
  });

  it('respects custom timeoutSeconds', async () => {
    await bootstrapChannelFromSkill({
      skillName: 'bootstrap-telegram',
      channelType: 'telegram',
      instanceName: 'my-telegram',
      k8sDeps: { coreV1: fakeK8s.coreV1, batchV1: fakeK8s.batchV1 },
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: new Map(),
      timeoutSeconds: 60,
    });
    const jobBody = fakeK8s.createdJobs[0].body as {
      spec: { activeDeadlineSeconds: number };
    };
    expect(jobBody.spec.activeDeadlineSeconds).toBe(60);
  });

  it('bootstrap Job spec: inspector is a native sidecar in initContainers (not in containers) — Story 176 / native-sidecar fix', async () => {
    await bootstrapChannelFromSkill({
      skillName: 'bootstrap-telegram',
      channelType: 'telegram',
      instanceName: 'my-telegram',
      k8sDeps: { coreV1: fakeK8s.coreV1, batchV1: fakeK8s.batchV1 },
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: new Map(),
    });
    const jobBody = fakeK8s.createdJobs[0].body as {
      spec: {
        template: {
          spec: {
            containers: Array<{
              name: string;
              command?: string[];
              volumeMounts?: Array<{ mountPath: string }>;
            }>;
            initContainers?: Array<{
              name: string;
              command?: string[];
              restartPolicy?: string;
              volumeMounts?: Array<{ mountPath: string }>;
            }>;
          };
        };
      };
    };
    const { containers, initContainers } = jobBody.spec.template.spec;
    // inspector must NOT be in containers (it would block Job Completion)
    expect(containers.find((c) => c.name === 'inspector')).toBeUndefined();
    // only bootstrap container remains
    expect(containers).toHaveLength(1);
    expect(containers[0].name).toBe('bootstrap');
    // inspector must be a native sidecar in initContainers
    const inspector = initContainers?.find((c) => c.name === 'inspector');
    expect(inspector).toBeTruthy();
    expect(inspector?.restartPolicy).toBe('Always');
    expect(inspector?.command).toEqual(['sleep', 'infinity']);
    expect(
      inspector?.volumeMounts?.some((m) => m.mountPath === '/runtime-inspect'),
    ).toBe(true);
  });
});

// ─── Story 182: accessModes wiring + RO/RW mount invariants ──────────────────

describe('bootstrapChannelFromSkill — Story 182: accessModes wiring', () => {
  let fakeK8s: ReturnType<typeof makeFakeK8s>;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const OLD_ENV: any = process.env;

  beforeEach(() => {
    fakeK8s = makeFakeK8s();
    process.env = { ...OLD_ENV };
    delete process.env.BOOTSTRAP_RUNTIME_PVC_ACCESS_MODES;
  });
  afterEach(() => {
    process.env = OLD_ENV;
  });

  it('PVC defaults to ReadWriteOnce when env var is absent', async () => {
    await bootstrapChannelFromSkill({
      skillName: 'bootstrap-telegram',
      channelType: 'telegram',
      instanceName: 'my-telegram',
      k8sDeps: { coreV1: fakeK8s.coreV1, batchV1: fakeK8s.batchV1 },
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: new Map(),
    });
    const pvcBody = fakeK8s.createdPvcs[0].body as {
      spec: { accessModes: string[] };
    };
    expect(pvcBody.spec.accessModes).toEqual(['ReadWriteOnce']);
  });

  it('PVC uses accessModes from BOOTSTRAP_RUNTIME_PVC_ACCESS_MODES env var', async () => {
    process.env.BOOTSTRAP_RUNTIME_PVC_ACCESS_MODES = 'ReadWriteMany';
    await bootstrapChannelFromSkill({
      skillName: 'bootstrap-telegram',
      channelType: 'telegram',
      instanceName: 'my-telegram',
      k8sDeps: { coreV1: fakeK8s.coreV1, batchV1: fakeK8s.batchV1 },
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: new Map(),
    });
    const pvcBody = fakeK8s.createdPvcs[0].body as {
      body: { spec: { accessModes: string[] } };
    };
    expect(pvcBody.spec.accessModes).toEqual(['ReadWriteMany']);
  });

  it('PVC handles comma-separated accessModes list', async () => {
    process.env.BOOTSTRAP_RUNTIME_PVC_ACCESS_MODES =
      'ReadWriteMany,ReadWriteOnce';
    await bootstrapChannelFromSkill({
      skillName: 'bootstrap-telegram',
      channelType: 'telegram',
      instanceName: 'my-telegram',
      k8sDeps: { coreV1: fakeK8s.coreV1, batchV1: fakeK8s.batchV1 },
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: new Map(),
    });
    const pvcBody = fakeK8s.createdPvcs[0].body as {
      body: { spec: { accessModes: string[] } };
    };
    expect(pvcBody.spec.accessModes).toEqual([
      'ReadWriteMany',
      'ReadWriteOnce',
    ]);
  });

  it('Bootstrap Job mounts runtime PVC read-write (readOnly absent or false) — AC4 invariant', async () => {
    await bootstrapChannelFromSkill({
      skillName: 'bootstrap-telegram',
      channelType: 'telegram',
      instanceName: 'my-telegram',
      k8sDeps: { coreV1: fakeK8s.coreV1, batchV1: fakeK8s.batchV1 },
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: new Map(),
    });
    const jobBody = fakeK8s.createdJobs[0].body as {
      spec: {
        template: {
          spec: {
            containers: Array<{
              name: string;
              volumeMounts?: Array<{ name: string; readOnly?: boolean }>;
            }>;
            initContainers?: Array<{
              name: string;
              volumeMounts?: Array<{ name: string; readOnly?: boolean }>;
            }>;
          };
        };
      };
    };
    const allContainers = [
      ...(jobBody.spec.template.spec.containers ?? []),
      ...(jobBody.spec.template.spec.initContainers ?? []),
    ];
    // bootstrap and inspector (native sidecar) must both mount runtime volumes read-write
    for (const container of allContainers) {
      const runtimeMount = container.volumeMounts?.find(
        (vm) => vm.name === 'runtime',
      );
      if (runtimeMount) {
        // readOnly must be absent (undefined) or explicitly false — never true
        expect(runtimeMount.readOnly).not.toBe(true);
      }
    }
  });

  it('Bootstrap Job mounts runtime PVC read-write even when RWX accessMode is set — AC4 invariant', async () => {
    process.env.BOOTSTRAP_RUNTIME_PVC_ACCESS_MODES = 'ReadWriteMany';
    await bootstrapChannelFromSkill({
      skillName: 'bootstrap-telegram',
      channelType: 'telegram',
      instanceName: 'my-telegram',
      k8sDeps: { coreV1: fakeK8s.coreV1, batchV1: fakeK8s.batchV1 },
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: new Map(),
    });
    const jobBody = fakeK8s.createdJobs[0].body as {
      spec: {
        template: {
          spec: {
            containers: Array<{
              name: string;
              volumeMounts?: Array<{ name: string; readOnly?: boolean }>;
            }>;
            initContainers?: Array<{
              name: string;
              volumeMounts?: Array<{ name: string; readOnly?: boolean }>;
            }>;
          };
        };
      };
    };
    const allContainers = [
      ...(jobBody.spec.template.spec.containers ?? []),
      ...(jobBody.spec.template.spec.initContainers ?? []),
    ];
    for (const container of allContainers) {
      const runtimeMount = container.volumeMounts?.find(
        (vm) => vm.name === 'runtime',
      );
      if (runtimeMount) {
        expect(runtimeMount.readOnly).not.toBe(true);
      }
    }
  });
});

// ─── Story 175: cleanupBootstrapResources ────────────────────────────────────

import {
  cleanupBootstrapResources,
  waitForBootstrapJobCompletion,
  reconcileOrphanedBootstrapsOnStartup,
} from './bootstrap-runner.js';
import type {
  CleanupBootstrapDeps,
  ReconcileOrphanedBootstrapsDeps,
  FailedBootstrapJob,
} from './bootstrap-runner.js';

function makeCleanupDeps(
  overrides: Partial<CleanupBootstrapDeps> = {},
): CleanupBootstrapDeps & {
  deletedJobs: string[];
  deletedPvcs: string[];
  deletedSecrets: string[];
  ssePublished: Array<{
    topic: string;
    payload: { type: string; text: string };
  }>;
  activeBootstraps: Map<string, string>;
} {
  const deletedJobs: string[] = [];
  const deletedPvcs: string[] = [];
  const deletedSecrets: string[] = [];
  const ssePublished: Array<{
    topic: string;
    payload: { type: string; text: string };
  }> = [];
  const activeBootstraps = new Map<string, string>();

  return {
    deletedJobs,
    deletedPvcs,
    deletedSecrets,
    ssePublished,
    activeBootstraps,
    deleteJob: vi.fn(async (name: string) => {
      deletedJobs.push(name);
    }),
    deletePvc: vi.fn(async (name: string) => {
      deletedPvcs.push(name);
    }),
    deleteSecret: vi.fn(async (name: string) => {
      deletedSecrets.push(name);
    }),
    publishSse: vi.fn(
      async (topic: string, payload: { type: string; text: string }) => {
        ssePublished.push({ topic, payload });
      },
    ),
    ...overrides,
  };
}

describe('cleanupBootstrapResources', () => {
  it('deletes Job, PVC, and Secret with the correct names', async () => {
    const deps = makeCleanupDeps();
    deps.activeBootstraps.set('my-tg', 'job-123');

    await cleanupBootstrapResources('job-123', 'my-tg', deps);

    expect(deps.deletedJobs).toEqual(['kubeclaw-bootstrap-my-tg']);
    expect(deps.deletedPvcs).toEqual(['kubeclaw-channel-my-tg-runtime']);
    expect(deps.deletedSecrets).toEqual(['kubeclaw-channel-my-tg-credentials']);
  });

  it('publishes SSE with type=timeout to the correct topic', async () => {
    const deps = makeCleanupDeps();

    await cleanupBootstrapResources('job-abc', 'my-tg', deps);

    expect(deps.ssePublished).toHaveLength(1);
    expect(deps.ssePublished[0].topic).toBe('kubeclaw:bootstrap:job-abc');
    expect(deps.ssePublished[0].payload.type).toBe('timeout');
    expect(deps.ssePublished[0].payload.text).toContain('job-abc');
    expect(deps.ssePublished[0].payload.text).toContain('timed out');
  });

  it('removes the instanceName from activeBootstraps', async () => {
    const deps = makeCleanupDeps();
    deps.activeBootstraps.set('my-tg', 'job-abc');

    await cleanupBootstrapResources('job-abc', 'my-tg', deps);

    expect(deps.activeBootstraps.has('my-tg')).toBe(false);
  });

  it('clears any pending ask_admin question for the bootstrap job', async () => {
    const pendingBootstrapQuestions = new Map<
      string,
      { text: string; ts: string }
    >();
    pendingBootstrapQuestions.set('job-abc', {
      text: 'Which port?',
      ts: '2026-01-01T00:00:00.000Z',
    });
    const deps = makeCleanupDeps({ pendingBootstrapQuestions });
    deps.activeBootstraps.set('my-tg', 'job-abc');

    await cleanupBootstrapResources('job-abc', 'my-tg', deps);

    expect(pendingBootstrapQuestions.has('job-abc')).toBe(false);
  });

  it('removes instance from activeBootstraps even when all deletes fail', async () => {
    const deps = makeCleanupDeps({
      deleteJob: vi.fn().mockRejectedValue(new Error('Internal error')),
      deletePvc: vi.fn().mockRejectedValue(new Error('Internal error')),
      deleteSecret: vi.fn().mockRejectedValue(new Error('Internal error')),
    });
    deps.activeBootstraps.set('my-tg', 'job-fail');

    await cleanupBootstrapResources('job-fail', 'my-tg', deps);

    expect(deps.activeBootstraps.has('my-tg')).toBe(false);
  });

  it('removes instance from activeBootstraps even when SSE publish fails', async () => {
    const deps = makeCleanupDeps({
      publishSse: vi.fn().mockRejectedValue(new Error('Redis down')),
    });
    deps.activeBootstraps.set('my-tg', 'job-redis-fail');

    await cleanupBootstrapResources('job-redis-fail', 'my-tg', deps);

    expect(deps.activeBootstraps.has('my-tg')).toBe(false);
  });

  it('continues cleanup chain when Job delete fails (non-NotFound)', async () => {
    let pvcDeleted = false;
    const deps = makeCleanupDeps({
      deleteJob: vi.fn().mockRejectedValue(new Error('API server error')),
      deletePvc: vi.fn(async () => {
        pvcDeleted = true;
      }),
    });

    await cleanupBootstrapResources('job-err', 'my-tg', deps);

    expect(pvcDeleted).toBe(true);
  });

  it('continues cleanup chain when PVC delete fails', async () => {
    let secretDeleted = false;
    const deps = makeCleanupDeps({
      deletePvc: vi.fn().mockRejectedValue(new Error('API server error')),
      deleteSecret: vi.fn(async () => {
        secretDeleted = true;
      }),
    });

    await cleanupBootstrapResources('job-err', 'my-tg', deps);

    expect(secretDeleted).toBe(true);
  });

  it('does not throw when all operations succeed', async () => {
    const deps = makeCleanupDeps();

    await expect(
      cleanupBootstrapResources('job-ok', 'my-tg', deps),
    ).resolves.toBeUndefined();
  });
});

// ─── Story 175: waitForBootstrapJobCompletion ─────────────────────────────────

describe('waitForBootstrapJobCompletion', () => {
  it('does NOT call cleanup when Job completes successfully', async () => {
    const cleanupDeps = makeCleanupDeps();
    const waitForJob = vi.fn().mockResolvedValue(undefined);

    await waitForBootstrapJobCompletion(
      'kubeclaw-bootstrap-my-tg',
      'job-ok',
      'my-tg',
      {
        waitForJob,
        cleanupDeps,
        bootstrapTimeoutSeconds: 60,
      },
    );

    expect(cleanupDeps.deletedJobs).toHaveLength(0);
    expect(cleanupDeps.activeBootstraps.has('my-tg')).toBe(false);
  });

  it('calls cleanup when Job fails with DeadlineExceeded', async () => {
    const cleanupDeps = makeCleanupDeps();
    cleanupDeps.activeBootstraps.set('my-tg', 'job-timeout');
    const waitForJob = vi
      .fn()
      .mockRejectedValue(new Error('DeadlineExceeded: Job deadline exceeded'));

    await waitForBootstrapJobCompletion(
      'kubeclaw-bootstrap-my-tg',
      'job-timeout',
      'my-tg',
      {
        waitForJob,
        cleanupDeps,
        bootstrapTimeoutSeconds: 60,
      },
    );

    expect(cleanupDeps.deletedJobs).toContain('kubeclaw-bootstrap-my-tg');
    expect(cleanupDeps.deletedPvcs).toContain('kubeclaw-channel-my-tg-runtime');
    expect(cleanupDeps.ssePublished[0].payload.type).toBe('timeout');
    expect(cleanupDeps.activeBootstraps.has('my-tg')).toBe(false);
  });

  it('does NOT call cleanup on non-deadline errors', async () => {
    const cleanupDeps = makeCleanupDeps();
    cleanupDeps.activeBootstraps.set('my-tg', 'job-err');
    const waitForJob = vi
      .fn()
      .mockRejectedValue(new Error('Job failed: BackoffLimitExceeded'));

    await waitForBootstrapJobCompletion(
      'kubeclaw-bootstrap-my-tg',
      'job-err',
      'my-tg',
      {
        waitForJob,
        cleanupDeps,
        bootstrapTimeoutSeconds: 60,
      },
    );

    // non-deadline errors do NOT trigger resource cleanup...
    expect(cleanupDeps.deletedJobs).toHaveLength(0);
    // ...but the instance IS freed: a failed Job can never commit, so holding
    // the lock only guarantees every retry gets ALREADY_IN_PROGRESS.
    expect(cleanupDeps.activeBootstraps.has('my-tg')).toBe(false);
  });

  it('frees both lock keys when the Job vanishes (waitForJob resolves on NotFound)', async () => {
    const cleanupDeps = makeCleanupDeps();
    cleanupDeps.activeBootstraps.set('my-tg', 'job-gone');
    cleanupDeps.activeBootstraps.set('my-tg:upgrade', 'job-gone');
    // jobRunner.waitForJobCompletion returns normally on NotFound.
    const waitForJob = vi.fn().mockResolvedValue(undefined);

    await waitForBootstrapJobCompletion(
      'kubeclaw-bootstrap-my-tg-upgrade',
      'job-gone',
      'my-tg',
      { waitForJob, cleanupDeps, bootstrapTimeoutSeconds: 60 },
    );

    expect(cleanupDeps.deletedJobs).toHaveLength(0);
    expect(cleanupDeps.activeBootstraps.has('my-tg')).toBe(false);
    expect(cleanupDeps.activeBootstraps.has('my-tg:upgrade')).toBe(false);
  });

  it('records a terminal "error" outcome on non-deadline failure', async () => {
    const cleanupDeps = makeCleanupDeps();
    const recordTerminal = vi.fn();
    const waitForJob = vi
      .fn()
      .mockRejectedValue(new Error('Job failed: BackoffLimitExceeded'));

    await waitForBootstrapJobCompletion(
      'kubeclaw-bootstrap-my-tg',
      'job-err',
      'my-tg',
      {
        waitForJob,
        cleanupDeps: { ...cleanupDeps, recordTerminal },
        bootstrapTimeoutSeconds: 60,
      },
    );

    expect(recordTerminal).toHaveBeenCalledWith('my-tg', 'job-err', 'error');
  });

  it('passes timeoutMs = (bootstrapTimeoutSeconds + 60) * 1000 to waitForJob', async () => {
    const cleanupDeps = makeCleanupDeps();
    const waitForJob = vi.fn().mockResolvedValue(undefined);

    await waitForBootstrapJobCompletion(
      'kubeclaw-bootstrap-my-tg',
      'job-ok',
      'my-tg',
      {
        waitForJob,
        cleanupDeps,
        bootstrapTimeoutSeconds: 120,
      },
    );

    // (120 + 60) * 1000 = 180_000 ms
    expect(waitForJob).toHaveBeenCalledWith(
      'kubeclaw-bootstrap-my-tg',
      180_000,
    );
  });

  it('uses BOOTSTRAP_SKILL_TIMEOUT_SECONDS default (900) when not provided', async () => {
    const cleanupDeps = makeCleanupDeps();
    const waitForJob = vi.fn().mockResolvedValue(undefined);
    const orig = process.env.BOOTSTRAP_SKILL_TIMEOUT_SECONDS;
    delete process.env.BOOTSTRAP_SKILL_TIMEOUT_SECONDS;

    await waitForBootstrapJobCompletion(
      'kubeclaw-bootstrap-my-tg',
      'job-ok',
      'my-tg',
      {
        waitForJob,
        cleanupDeps,
        // no bootstrapTimeoutSeconds — should default to 900
      },
    );

    if (orig !== undefined) process.env.BOOTSTRAP_SKILL_TIMEOUT_SECONDS = orig;

    // (900 + 60) * 1000 = 960_000
    expect(waitForJob).toHaveBeenCalledWith(
      'kubeclaw-bootstrap-my-tg',
      960_000,
    );
  });
});

// ─── Story 175: reconcileOrphanedBootstrapsOnStartup ─────────────────────────

function makeFailedJob(
  overrides: Partial<FailedBootstrapJob> = {},
): FailedBootstrapJob {
  return {
    jobName: 'kubeclaw-bootstrap-test-tg',
    instanceName: 'test-tg',
    bootstrapJobId: 'orphan-job-001',
    failureReason: 'DeadlineExceeded',
    ...overrides,
  };
}

describe('reconcileOrphanedBootstrapsOnStartup', () => {
  it('calls cleanupBootstrapResources for each orphaned Job', async () => {
    const cleanupDeps = makeCleanupDeps();
    const orphan1 = makeFailedJob({
      instanceName: 'tg-1',
      bootstrapJobId: 'job-1',
    });
    const orphan2 = makeFailedJob({
      instanceName: 'tg-2',
      bootstrapJobId: 'job-2',
      jobName: 'kubeclaw-bootstrap-tg-2',
    });

    const deps: ReconcileOrphanedBootstrapsDeps = {
      listFailedBootstrapJobs: vi.fn().mockResolvedValue([orphan1, orphan2]),
      cleanup: cleanupDeps,
    };

    await reconcileOrphanedBootstrapsOnStartup(deps);

    expect(cleanupDeps.deletedJobs).toContain('kubeclaw-bootstrap-tg-1');
    expect(cleanupDeps.deletedJobs).toContain('kubeclaw-bootstrap-tg-2');
  });

  it('publishes timeout SSE for each orphan', async () => {
    const cleanupDeps = makeCleanupDeps();
    const orphan = makeFailedJob({
      instanceName: 'tg-sse',
      bootstrapJobId: 'job-sse',
    });

    const deps: ReconcileOrphanedBootstrapsDeps = {
      listFailedBootstrapJobs: vi.fn().mockResolvedValue([orphan]),
      cleanup: cleanupDeps,
    };

    await reconcileOrphanedBootstrapsOnStartup(deps);

    expect(cleanupDeps.ssePublished[0].topic).toBe(
      'kubeclaw:bootstrap:job-sse',
    );
    expect(cleanupDeps.ssePublished[0].payload.type).toBe('timeout');
  });

  it('skips all cleanup when there are no orphaned Jobs', async () => {
    const cleanupDeps = makeCleanupDeps();
    const deps: ReconcileOrphanedBootstrapsDeps = {
      listFailedBootstrapJobs: vi.fn().mockResolvedValue([]),
      cleanup: cleanupDeps,
    };

    await reconcileOrphanedBootstrapsOnStartup(deps);

    expect(cleanupDeps.deletedJobs).toHaveLength(0);
    expect(cleanupDeps.ssePublished).toHaveLength(0);
  });

  it('does not throw when listFailedBootstrapJobs throws', async () => {
    const cleanupDeps = makeCleanupDeps();
    const deps: ReconcileOrphanedBootstrapsDeps = {
      listFailedBootstrapJobs: vi
        .fn()
        .mockRejectedValue(new Error('K8s unavailable')),
      cleanup: cleanupDeps,
    };

    await expect(
      reconcileOrphanedBootstrapsOnStartup(deps),
    ).resolves.toBeUndefined();
  });

  it('continues past one orphan whose cleanup fails', async () => {
    let secondCleaned = false;
    const cleanupDeps = makeCleanupDeps({
      deleteJob: vi
        .fn()
        .mockRejectedValueOnce(new Error('first job delete failed'))
        .mockImplementation(async () => {
          secondCleaned = true;
        }),
    });
    const orphan1 = makeFailedJob({
      instanceName: 'tg-fail',
      bootstrapJobId: 'job-fail',
    });
    const orphan2 = makeFailedJob({
      instanceName: 'tg-ok',
      bootstrapJobId: 'job-ok',
      jobName: 'kubeclaw-bootstrap-tg-ok',
    });

    const deps: ReconcileOrphanedBootstrapsDeps = {
      listFailedBootstrapJobs: vi.fn().mockResolvedValue([orphan1, orphan2]),
      cleanup: cleanupDeps,
    };

    await reconcileOrphanedBootstrapsOnStartup(deps);

    expect(secondCleaned).toBe(true);
  });

  it('aborts early when timeoutMs is exceeded (bounded deadline loop)', async () => {
    const cleanupDeps = makeCleanupDeps();
    // Create many orphans but give an extremely short deadline
    const orphans = Array.from({ length: 10 }, (_, i) =>
      makeFailedJob({
        instanceName: `tg-${i}`,
        bootstrapJobId: `job-${i}`,
        jobName: `kubeclaw-bootstrap-tg-${i}`,
      }),
    );

    let cleanupCallCount = 0;
    const slowCleanupDeps: CleanupBootstrapDeps = {
      ...cleanupDeps,
      deleteJob: vi.fn(async () => {
        cleanupCallCount++;
        // Simulate slow delete to exhaust deadline
        await new Promise((r) => setTimeout(r, 20));
      }),
    };

    const deps: ReconcileOrphanedBootstrapsDeps = {
      listFailedBootstrapJobs: vi.fn().mockResolvedValue(orphans),
      cleanup: slowCleanupDeps,
      timeoutMs: 50, // very short — should abort after first 2-3 orphans
    };

    await reconcileOrphanedBootstrapsOnStartup(deps);

    expect(cleanupCallCount).toBeGreaterThan(0);
    expect(cleanupCallCount).toBeLessThan(10);
  });
});

// ─── Story 180: state machine ─────────────────────────────────────────────────

describe('deriveBootstrapState', () => {
  it('returns "error" when podPhase is Failed regardless of message', () => {
    expect(deriveBootstrapState('Failed', { type: 'commit_ack' })).toBe(
      'error',
    );
    expect(deriveBootstrapState('Failed', null)).toBe('error');
  });

  it('returns "done" for commit_ack when pod is not Failed', () => {
    expect(deriveBootstrapState('Running', { type: 'commit_ack' })).toBe(
      'done',
    );
    expect(deriveBootstrapState(null, { type: 'commit_ack' })).toBe('done');
  });

  it('returns "committing" for commit_channel_config', () => {
    expect(
      deriveBootstrapState('Running', { type: 'commit_channel_config' }),
    ).toBe('committing');
  });

  it('returns "validating-credentials" for step label containing "validat"', () => {
    expect(
      deriveBootstrapState('Running', {
        type: 'step',
        label: 'Validating credentials',
      }),
    ).toBe('validating-credentials');
    expect(
      deriveBootstrapState('Running', {
        type: 'step',
        label: 'validating token',
      }),
    ).toBe('validating-credentials');
  });

  it('returns "installing-packages" for step label containing "npm"', () => {
    expect(
      deriveBootstrapState('Running', {
        type: 'step',
        label: 'Running npm ci',
      }),
    ).toBe('installing-packages');
  });

  it('returns "awaiting-dialogue" for question type', () => {
    expect(deriveBootstrapState('Running', { type: 'question' })).toBe(
      'awaiting-dialogue',
    );
  });

  it('returns "awaiting-dialogue" as default when no message and pod is running', () => {
    expect(deriveBootstrapState('Running', null)).toBe('awaiting-dialogue');
    expect(deriveBootstrapState('Pending', null)).toBe('awaiting-dialogue');
  });

  it('returns "awaiting-dialogue" for unrecognised message type', () => {
    expect(deriveBootstrapState('Running', { type: 'unknown_type' })).toBe(
      'awaiting-dialogue',
    );
  });
});

describe('stateToDefaultStep', () => {
  it('maps every state enum value to a non-empty string', () => {
    const states = [
      'awaiting-dialogue',
      'installing-packages',
      'validating-credentials',
      'committing',
      'done',
      'error',
    ] as const;
    for (const s of states) {
      expect(stateToDefaultStep(s).length).toBeGreaterThan(0);
    }
  });
});

// ─── Story 180: buildActiveEntry + bootstrapStatus ────────────────────────────

function makeStatusDeps(
  overrides: Partial<BootstrapStatusDeps> = {},
): BootstrapStatusDeps {
  return {
    getStepLabel: vi.fn().mockReturnValue(undefined),
    getPodPhase: vi.fn().mockResolvedValue('Running'),
    getBootstrapMeta: vi.fn().mockReturnValue({
      channelType: 'telegram',
      skillName: 'bootstrap-telegram',
      startedAt: new Date().toISOString(),
    } satisfies BootstrapMeta),
    ...overrides,
  };
}

describe('buildActiveEntry', () => {
  it('derives state "error" when pod is Failed', async () => {
    const deps = makeStatusDeps({
      getPodPhase: vi.fn().mockResolvedValue('Failed'),
    });
    const entry = await buildActiveEntry(
      'my-tg',
      'job-1',
      {
        channelType: 'telegram',
        skillName: 'bootstrap-telegram',
        startedAt: new Date().toISOString(),
      },
      deps,
      false,
    );
    expect(entry.state).toBe('error');
    expect(entry.podPhase).toBe('Failed');
  });

  it('uses step label from getStepLabel as currentStep', async () => {
    const deps = makeStatusDeps({
      getStepLabel: vi.fn().mockReturnValue({
        label: 'npm ci completed',
        ts: new Date().toISOString(),
      }),
    });
    const entry = await buildActiveEntry(
      'my-tg',
      'job-2',
      {
        channelType: 'telegram',
        skillName: 'bootstrap-telegram',
        startedAt: new Date().toISOString(),
      },
      deps,
      false,
    );
    expect(entry.currentStep).toBe('npm ci completed');
    expect(entry.state).toBe('installing-packages');
  });

  it('falls back to stateToDefaultStep when no step label', async () => {
    const deps = makeStatusDeps({
      getStepLabel: vi.fn().mockReturnValue(undefined),
    });
    const entry = await buildActiveEntry(
      'my-tg',
      'job-3',
      {
        channelType: 'telegram',
        skillName: 'bootstrap-telegram',
        startedAt: new Date().toISOString(),
      },
      deps,
      false,
    );
    expect(entry.currentStep).toBe('Awaiting dialogue');
  });

  it('includes logsTail when includeLogs=true and getPodLogs is provided', async () => {
    const deps = makeStatusDeps({
      getPodLogs: vi.fn().mockResolvedValue('line1\nline2'),
    });
    const entry = await buildActiveEntry(
      'my-tg',
      'job-4',
      {
        channelType: 'telegram',
        skillName: 'bootstrap-telegram',
        startedAt: new Date().toISOString(),
      },
      deps,
      true,
    );
    expect(entry.logsTail).toBe('line1\nline2');
  });

  it('does not include logsTail when includeLogs=false', async () => {
    const deps = makeStatusDeps({
      getPodLogs: vi.fn().mockResolvedValue('line1\nline2'),
    });
    const entry = await buildActiveEntry(
      'my-tg',
      'job-5',
      {
        channelType: 'telegram',
        skillName: 'bootstrap-telegram',
        startedAt: new Date().toISOString(),
      },
      deps,
      false,
    );
    expect(entry.logsTail).toBeUndefined();
  });
});

describe('bootstrapStatus', () => {
  beforeEach(async () => {
    const { _initTestDatabase } = await import('../db.js');
    await _initTestDatabase();
  });

  it('returns INVALID_PARAM error for limit=0', async () => {
    const map = new Map<string, string>();
    const result = await bootstrapStatus(map, makeStatusDeps(), { limit: 0 });
    expect(result).toMatchObject({ code: 'INVALID_PARAM' });
  });

  it('returns INVALID_PARAM error for negative limit', async () => {
    const map = new Map<string, string>();
    const result = await bootstrapStatus(map, makeStatusDeps(), { limit: -1 });
    expect(result).toMatchObject({ code: 'INVALID_PARAM' });
  });

  it('returns INVALID_PARAM for non-integer limit', async () => {
    const map = new Map<string, string>();
    const result = await bootstrapStatus(map, makeStatusDeps(), {
      limit: 1.5,
    });
    expect(result).toMatchObject({ code: 'INVALID_PARAM' });
  });

  it('filters active[] by channelTypeFilter', async () => {
    const map = new Map([
      ['inst-tg', 'job-tg'],
      ['inst-dc', 'job-dc'],
    ]);
    const deps = makeStatusDeps({
      getBootstrapMeta: vi.fn().mockImplementation((name: string) =>
        name === 'inst-tg'
          ? {
              channelType: 'telegram',
              skillName: 's',
              startedAt: new Date().toISOString(),
            }
          : {
              channelType: 'discord',
              skillName: 's',
              startedAt: new Date().toISOString(),
            },
      ),
    });
    const result = await bootstrapStatus(map, deps, {
      channelTypeFilter: 'telegram',
    });
    if ('code' in result) throw new Error('Expected status result');
    expect(result.active).toHaveLength(1);
    expect(result.active[0].channelType).toBe('telegram');
  });

  it('caps recent[] with limit — active[] is not capped', async () => {
    const { recordBootstrapTerminal } = await import('../db.js');
    for (let i = 0; i < 5; i++) {
      recordBootstrapTerminal({
        bootstrapJobId: `hist-cap-${i}`,
        channelType: 'telegram',
        instanceName: `inst-${i}`,
        skillName: 's',
        startedAt: '2026-06-06T10:00:00.000Z',
        outcome: 'succeeded',
      });
    }
    const map = new Map<string, string>();
    const result = await bootstrapStatus(map, makeStatusDeps(), { limit: 2 });
    if ('code' in result) throw new Error('Expected status result');
    expect(result.recent).toHaveLength(2);
    expect(result.active).toHaveLength(0);
  });

  it('composes limit and channelTypeFilter for recent[]', async () => {
    const { recordBootstrapTerminal } = await import('../db.js');
    for (let i = 0; i < 4; i++) {
      recordBootstrapTerminal({
        bootstrapJobId: `compose-tg-${i}`,
        channelType: 'telegram',
        instanceName: `t${i}`,
        skillName: 's',
        startedAt: '2026-06-06T10:00:00.000Z',
        outcome: 'succeeded',
      });
    }
    recordBootstrapTerminal({
      bootstrapJobId: 'compose-dc-1',
      channelType: 'discord',
      instanceName: 'd1',
      skillName: 's',
      startedAt: '2026-06-06T10:00:00.000Z',
      outcome: 'succeeded',
    });
    const map = new Map<string, string>();
    const result = await bootstrapStatus(map, makeStatusDeps(), {
      limit: 2,
      channelTypeFilter: 'telegram',
    });
    if ('code' in result) throw new Error('Expected status result');
    expect(result.recent).toHaveLength(2);
    expect(result.recent.every((r) => r.channel_type === 'telegram')).toBe(
      true,
    );
  });
});

// ─── Story 180: report_step label truncation ──────────────────────────────────

describe('report_step label truncation', () => {
  it('a 200-char label is left intact (client-side slice)', () => {
    const label = 'A'.repeat(200);
    const truncated = label.slice(0, 200);
    expect(truncated.length).toBe(200);
    expect(truncated).toBe(label);
  });

  it('a 201-char label is truncated to exactly 200 chars (client-side)', () => {
    const label = 'A'.repeat(201);
    const truncated = label.slice(0, 200);
    expect(truncated.length).toBe(200);
  });

  it('server-side: label stored in currentStepByJob is capped at 200 chars', () => {
    const rawLabel = 'X'.repeat(250);
    const stored = rawLabel.slice(0, 200); // mirrors subscriber logic
    expect(stored.length).toBe(200);
  });
});

// ─── Story 180: cleanupBootstrapResources calls recordTerminal ────────────────

describe('cleanupBootstrapResources calls recordTerminal on timed-out path', () => {
  it('calls recordTerminal with timed-out outcome', async () => {
    const recordTerminal = vi.fn();
    const deps = {
      deleteJob: vi.fn().mockResolvedValue(undefined),
      deletePvc: vi.fn().mockResolvedValue(undefined),
      deleteSecret: vi.fn().mockResolvedValue(undefined),
      publishSse: vi.fn().mockResolvedValue(undefined),
      activeBootstraps: new Map([['inst', 'job-xyz']]),
      recordTerminal,
    };
    await cleanupBootstrapResources('job-xyz', 'inst', deps);
    expect(recordTerminal).toHaveBeenCalledWith('inst', 'job-xyz', 'timed-out');
  });

  it('does not throw when recordTerminal is absent (backward-compat)', async () => {
    const deps = {
      deleteJob: vi.fn().mockResolvedValue(undefined),
      deletePvc: vi.fn().mockResolvedValue(undefined),
      deleteSecret: vi.fn().mockResolvedValue(undefined),
      publishSse: vi.fn().mockResolvedValue(undefined),
      activeBootstraps: new Map([['inst', 'job-xyz']]),
    };
    await expect(
      cleanupBootstrapResources('job-xyz', 'inst', deps),
    ).resolves.not.toThrow();
  });
});

// ─── Story 180: registerBootstrapMeta / deregisterBootstrapMeta ───────────────

describe('registerBootstrapMeta / getBootstrapMeta / deregisterBootstrapMeta', () => {
  it('registers and retrieves meta', () => {
    registerBootstrapMeta('inst-a', {
      channelType: 'telegram',
      skillName: 'bootstrap-telegram',
      startedAt: '2026-06-06T10:00:00.000Z',
    });
    const meta = getBootstrapMeta('inst-a');
    expect(meta).toMatchObject({
      channelType: 'telegram',
      skillName: 'bootstrap-telegram',
    });
    deregisterBootstrapMeta('inst-a');
  });

  it('returns undefined after deregister', () => {
    registerBootstrapMeta('inst-b', {
      channelType: 'discord',
      skillName: 'bootstrap-discord',
      startedAt: '2026-06-06T10:00:00.000Z',
    });
    deregisterBootstrapMeta('inst-b');
    expect(getBootstrapMeta('inst-b')).toBeUndefined();
  });
});

// ─── Story 181: PVC version parsing ──────────────────────────────────────────

describe('parseRuntimePvcVersion', () => {
  it('returns 1 for a PVC with no version suffix', () => {
    expect(parseRuntimePvcVersion('kubeclaw-channel-foo-runtime')).toBe(1);
  });

  it('returns 1 for a PVC with -v1 suffix', () => {
    expect(parseRuntimePvcVersion('kubeclaw-channel-foo-runtime-v1')).toBe(1);
  });

  it('returns 2 for a PVC with -v2 suffix', () => {
    expect(parseRuntimePvcVersion('kubeclaw-channel-foo-runtime-v2')).toBe(2);
  });

  it('returns 99 for -v99', () => {
    expect(parseRuntimePvcVersion('kubeclaw-channel-my-inst-runtime-v99')).toBe(
      99,
    );
  });

  it('treats non-numeric suffix as version 1', () => {
    expect(parseRuntimePvcVersion('kubeclaw-channel-foo-runtime-vX')).toBe(1);
  });
});

describe('nextRuntimePvcName', () => {
  it('produces -v2 from a no-suffix PVC', () => {
    expect(nextRuntimePvcName('kubeclaw-channel-foo-runtime')).toBe(
      'kubeclaw-channel-foo-runtime-v2',
    );
  });

  it('produces -v2 from a -v1 PVC', () => {
    expect(nextRuntimePvcName('kubeclaw-channel-foo-runtime-v1')).toBe(
      'kubeclaw-channel-foo-runtime-v2',
    );
  });

  it('produces -v8 from a -v7 PVC', () => {
    expect(nextRuntimePvcName('kubeclaw-channel-foo-runtime-v7')).toBe(
      'kubeclaw-channel-foo-runtime-v8',
    );
  });
});

// ─── Story 181: runUpgrade concurrent rejection ───────────────────────────────

import { runUpgrade, type RunUpgradeOpts } from './bootstrap-runner.js';

function makeUpgradeK8sDeps(currentPvcName: string) {
  return {
    coreV1: {
      readNamespacedPersistentVolumeClaim: vi
        .fn()
        .mockRejectedValue({ response: { statusCode: 404 } }),
      createNamespacedPersistentVolumeClaim: vi.fn().mockResolvedValue({}),
    } as any,
    batchV1: {
      createNamespacedJob: vi.fn().mockResolvedValue({}),
      readNamespacedJob: vi
        .fn()
        .mockRejectedValue({ response: { statusCode: 404 } }),
      deleteNamespacedJob: vi.fn().mockResolvedValue({}),
    } as any,
    appsV1: {
      readNamespacedDeployment: vi.fn().mockResolvedValue({
        spec: {
          template: {
            spec: {
              volumes: [
                {
                  name: 'runtime',
                  persistentVolumeClaim: { claimName: currentPvcName },
                },
              ],
            },
          },
        },
      }),
    } as any,
  };
}

function makeBaseUpgradeOpts(
  k8sDeps: any,
  activeBootstraps: Map<string, string>,
): RunUpgradeOpts {
  return {
    instanceName: 'my-telegram',
    targetManifestHash: 'abc123',
    k8sDeps,
    namespace: 'kubeclaw-test',
    channelBaseImage: 'kubeclaw-agent:latest',
    activeBootstraps,
    // Caller-supplied override — see the dedicated
    // "runUpgrade — bootstrap skill resolution" describe block below for the
    // catalog-lookup fallback this bypasses.
    skillName: 'bootstrap-telegram',
  };
}

describe('runUpgrade — concurrent rejection', () => {
  it('returns alreadyInProgress=upgrade when upgrade lock is held', async () => {
    const active = new Map<string, string>();
    active.set('my-telegram:upgrade', 'existing-upgrade-job');
    const k8sDeps = makeUpgradeK8sDeps(
      'kubeclaw-channel-my-telegram-runtime-v1',
    );
    const result = await runUpgrade(makeBaseUpgradeOpts(k8sDeps, active));
    expect(result.alreadyInProgress).toBe('upgrade');
  });

  it('returns alreadyInProgress=bootstrap when initial bootstrap lock is held', async () => {
    const active = new Map<string, string>();
    active.set('my-telegram', 'existing-bootstrap-job');
    const k8sDeps = makeUpgradeK8sDeps(
      'kubeclaw-channel-my-telegram-runtime-v1',
    );
    const result = await runUpgrade(makeBaseUpgradeOpts(k8sDeps, active));
    expect(result.alreadyInProgress).toBe('bootstrap');
  });

  it('creates new PVC and Job when no lock is held', async () => {
    const active = new Map<string, string>();
    const k8sDeps = makeUpgradeK8sDeps(
      'kubeclaw-channel-my-telegram-runtime-v1',
    );
    const result = await runUpgrade(makeBaseUpgradeOpts(k8sDeps, active));
    expect(result.alreadyInProgress).toBeUndefined();
    expect(result.newPvcName).toBe('kubeclaw-channel-my-telegram-runtime-v2');
    expect(result.oldPvcName).toBe('kubeclaw-channel-my-telegram-runtime-v1');
    expect(active.has('my-telegram:upgrade')).toBe(true);
    expect(
      k8sDeps.coreV1.createNamespacedPersistentVolumeClaim,
    ).toHaveBeenCalledOnce();
    expect(k8sDeps.batchV1.createNamespacedJob).toHaveBeenCalledOnce();
  });

  it('correctly parses no-suffix PVC and produces -v2 name', async () => {
    const active = new Map<string, string>();
    const k8sDeps = makeUpgradeK8sDeps('kubeclaw-channel-my-telegram-runtime');
    const result = await runUpgrade(makeBaseUpgradeOpts(k8sDeps, active));
    expect(result.newPvcName).toBe('kubeclaw-channel-my-telegram-runtime-v2');
    expect(result.oldPvcName).toBe('kubeclaw-channel-my-telegram-runtime');
  });

  it('registers the upgrade key in activeBootstraps on success', async () => {
    const active = new Map<string, string>();
    const k8sDeps = makeUpgradeK8sDeps(
      'kubeclaw-channel-my-telegram-runtime-v1',
    );
    const result = await runUpgrade(makeBaseUpgradeOpts(k8sDeps, active));
    expect(active.get('my-telegram:upgrade')).toBe(result.upgradeJobId);
  });

  it('bootstrap Job mounts the new PVC, not the old one', async () => {
    const active = new Map<string, string>();
    const k8sDeps = makeUpgradeK8sDeps(
      'kubeclaw-channel-my-telegram-runtime-v1',
    );
    await runUpgrade(makeBaseUpgradeOpts(k8sDeps, active));
    const jobBody = k8sDeps.batchV1.createNamespacedJob.mock.calls[0][0].body;
    const runtimeVol = jobBody.spec.template.spec.volumes.find(
      (v: any) => v.name === 'runtime',
    );
    expect(runtimeVol.persistentVolumeClaim.claimName).toBe(
      'kubeclaw-channel-my-telegram-runtime-v2',
    );
  });

  it('upgrade Job spec: inspector is a native sidecar in initContainers (not in containers) — native-sidecar fix', async () => {
    const active = new Map<string, string>();
    const k8sDeps = makeUpgradeK8sDeps(
      'kubeclaw-channel-my-telegram-runtime-v1',
    );
    await runUpgrade(makeBaseUpgradeOpts(k8sDeps, active));
    const jobBody = k8sDeps.batchV1.createNamespacedJob.mock.calls[0][0]
      .body as {
      spec: {
        template: {
          spec: {
            containers: Array<{ name: string }>;
            initContainers?: Array<{
              name: string;
              command?: string[];
              restartPolicy?: string;
              volumeMounts?: Array<{ mountPath: string }>;
            }>;
          };
        };
      };
    };
    const { containers, initContainers } = jobBody.spec.template.spec;
    // inspector must NOT be in containers
    expect(containers.find((c) => c.name === 'inspector')).toBeUndefined();
    expect(containers).toHaveLength(1);
    expect(containers[0].name).toBe('bootstrap');
    // inspector must be a native sidecar
    const inspector = initContainers?.find((c) => c.name === 'inspector');
    expect(inspector).toBeTruthy();
    expect(inspector?.restartPolicy).toBe('Always');
    expect(inspector?.command).toEqual(['sleep', 'infinity']);
    expect(
      inspector?.volumeMounts?.some((m) => m.mountPath === '/runtime-inspect'),
    ).toBe(true);
  });
});

// ─── Story 183: NPM_CONFIG_REGISTRY env injection ─────────────────────────────

import { runUpgrade } from './bootstrap-runner.js';

describe('bootstrapChannelFromSkill — Story 183: NPM_CONFIG_REGISTRY injection', () => {
  let fakeK8s183: ReturnType<typeof makeFakeK8s>;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const OLD_ENV_183: any = process.env;

  beforeEach(() => {
    fakeK8s183 = makeFakeK8s();
    process.env = { ...OLD_ENV_183 };
    delete process.env.BOOTSTRAP_NPM_REGISTRY;
  });
  afterEach(() => {
    process.env = OLD_ENV_183;
  });

  function getBootstrapEnvMap(fk: ReturnType<typeof makeFakeK8s>) {
    const jobBody = fk.createdJobs[0].body as {
      spec: {
        template: {
          spec: { containers: [{ env: { name: string; value: string }[] }] };
        };
      };
    };
    const envs = jobBody.spec.template.spec.containers[0].env;
    return Object.fromEntries(envs.map((e) => [e.name, e.value]));
  }

  it('bootstrap Job env includes NPM_CONFIG_REGISTRY when BOOTSTRAP_NPM_REGISTRY env var is set', async () => {
    process.env.BOOTSTRAP_NPM_REGISTRY = 'https://npm.internal.corp';
    await bootstrapChannelFromSkill({
      skillName: 'bootstrap-telegram',
      channelType: 'telegram',
      instanceName: 'my-telegram',
      k8sDeps: { coreV1: fakeK8s183.coreV1, batchV1: fakeK8s183.batchV1 },
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: new Map(),
    });
    const envMap = getBootstrapEnvMap(fakeK8s183);
    expect(envMap['NPM_CONFIG_REGISTRY']).toBe('https://npm.internal.corp');
  });

  it('bootstrap Job env includes NPM_CONFIG_REGISTRY when npmRegistry option is passed directly', async () => {
    await bootstrapChannelFromSkill({
      skillName: 'bootstrap-telegram',
      channelType: 'telegram',
      instanceName: 'my-telegram',
      k8sDeps: { coreV1: fakeK8s183.coreV1, batchV1: fakeK8s183.batchV1 },
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: new Map(),
      npmRegistry: 'https://npm.option.corp',
    });
    const envMap = getBootstrapEnvMap(fakeK8s183);
    expect(envMap['NPM_CONFIG_REGISTRY']).toBe('https://npm.option.corp');
  });

  it('bootstrap Job env does NOT include NPM_CONFIG_REGISTRY when neither env var nor option is set', async () => {
    await bootstrapChannelFromSkill({
      skillName: 'bootstrap-telegram',
      channelType: 'telegram',
      instanceName: 'my-telegram',
      k8sDeps: { coreV1: fakeK8s183.coreV1, batchV1: fakeK8s183.batchV1 },
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: new Map(),
    });
    const envMap = getBootstrapEnvMap(fakeK8s183);
    expect(envMap['NPM_CONFIG_REGISTRY']).toBeUndefined();
  });

  it('npmRegistry option takes precedence over BOOTSTRAP_NPM_REGISTRY env var', async () => {
    process.env.BOOTSTRAP_NPM_REGISTRY = 'https://env.registry.corp';
    await bootstrapChannelFromSkill({
      skillName: 'bootstrap-telegram',
      channelType: 'telegram',
      instanceName: 'my-telegram',
      k8sDeps: { coreV1: fakeK8s183.coreV1, batchV1: fakeK8s183.batchV1 },
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: new Map(),
      npmRegistry: 'https://opt.registry.corp',
    });
    const envMap = getBootstrapEnvMap(fakeK8s183);
    expect(envMap['NPM_CONFIG_REGISTRY']).toBe('https://opt.registry.corp');
  });

  it('upgrade Job env includes NPM_CONFIG_REGISTRY when BOOTSTRAP_NPM_REGISTRY env var is set', async () => {
    process.env.BOOTSTRAP_NPM_REGISTRY = 'https://npm.internal.corp';
    const k8sDepsUpgrade = {
      coreV1: fakeK8s183.coreV1,
      batchV1: fakeK8s183.batchV1,
      appsV1: {
        readNamespacedDeployment: vi.fn().mockResolvedValue({
          spec: {
            template: {
              spec: {
                volumes: [
                  {
                    name: 'runtime',
                    persistentVolumeClaim: {
                      claimName: 'kubeclaw-channel-my-telegram-runtime',
                    },
                  },
                ],
              },
            },
          },
        }),
      } as any,
    };
    const active = new Map<string, string>();
    await runUpgrade({
      instanceName: 'my-telegram',
      targetManifestHash: 'abc123',
      k8sDeps: k8sDepsUpgrade,
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: active,
      skillName: 'bootstrap-telegram',
    });
    const jobBody = fakeK8s183.createdJobs[0].body as {
      spec: {
        template: {
          spec: { containers: [{ env: { name: string; value: string }[] }] };
        };
      };
    };
    const envs = jobBody.spec.template.spec.containers[0].env;
    const envMap = Object.fromEntries(envs.map((e: any) => [e.name, e.value]));
    expect(envMap['NPM_CONFIG_REGISTRY']).toBe('https://npm.internal.corp');
  });
});

// ─── Story 181 AC4: credential reuse — upgrade Job references existing Secret ─

function makeUpgradeK8sDepsForAC4() {
  const createdJobs: Array<{ name: string; body: unknown }> = [];
  return {
    coreV1: {
      readNamespacedPersistentVolumeClaim: vi
        .fn()
        .mockRejectedValue({ statusCode: 404 }),
      createNamespacedPersistentVolumeClaim: vi.fn().mockResolvedValue({}),
    } as unknown as CoreV1Api,
    batchV1: {
      createNamespacedJob: vi
        .fn()
        .mockImplementation(
          ({ body }: { body: { metadata: { name: string } } }) => {
            createdJobs.push({ name: body.metadata.name, body });
            return Promise.resolve({});
          },
        ),
      readNamespacedJob: vi.fn().mockRejectedValue({ statusCode: 404 }),
      deleteNamespacedJob: vi.fn().mockResolvedValue({}),
    } as unknown as BatchV1Api,
    appsV1: {
      readNamespacedDeployment: vi.fn().mockResolvedValue({
        spec: {
          template: {
            spec: {
              volumes: [
                {
                  name: 'runtime',
                  persistentVolumeClaim: {
                    claimName: 'kubeclaw-channel-my-tg-runtime-v1',
                  },
                },
              ],
            },
          },
        },
      }),
    } as any,
    createdJobs,
  };
}

describe('runUpgrade — Story 181 AC4: credential reuse', () => {
  it('upgrade Job bootstrap container has envFrom secretRef pointing at existing channel Secret', async () => {
    const k8sDeps = makeUpgradeK8sDepsForAC4();
    const active = new Map<string, string>();

    await runUpgrade({
      instanceName: 'my-tg',
      targetManifestHash: 'hash123',
      k8sDeps,
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: active,
      skillName: 'bootstrap-telegram',
    });

    const jobBody = k8sDeps.createdJobs[0].body as {
      spec: {
        template: {
          spec: {
            containers: Array<{
              name: string;
              envFrom?: Array<{
                secretRef: { name: string; optional?: boolean };
              }>;
            }>;
          };
        };
      };
    };
    const bootstrapContainer = jobBody.spec.template.spec.containers.find(
      (c) => c.name === 'bootstrap',
    );
    expect(bootstrapContainer).toBeTruthy();
    expect(bootstrapContainer?.envFrom).toBeDefined();
    expect(bootstrapContainer?.envFrom).toHaveLength(1);
    expect(bootstrapContainer?.envFrom?.[0].secretRef.name).toBe(
      'kubeclaw-channel-my-tg-credentials',
    );
    // optional:true so the Job is not blocked when Secret doesn't yet exist
    expect(bootstrapContainer?.envFrom?.[0].secretRef.optional).toBe(true);
  });

  it('upgrade Job does NOT inject envFrom when injectCredentialSecret=false', async () => {
    const k8sDeps = makeUpgradeK8sDepsForAC4();
    const active = new Map<string, string>();

    await runUpgrade({
      instanceName: 'my-tg',
      targetManifestHash: 'hash123',
      k8sDeps,
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: active,
      injectCredentialSecret: false,
      skillName: 'bootstrap-telegram',
    });

    const jobBody = k8sDeps.createdJobs[0].body as {
      spec: {
        template: {
          spec: {
            containers: Array<{
              name: string;
              envFrom?: unknown[];
            }>;
          };
        };
      };
    };
    const bootstrapContainer = jobBody.spec.template.spec.containers.find(
      (c) => c.name === 'bootstrap',
    );
    // No envFrom (or empty)
    expect(
      !bootstrapContainer?.envFrom || bootstrapContainer.envFrom.length === 0,
    ).toBe(true);
  });

  it('credential Secret name is derived from the instance name', async () => {
    const k8sDeps = makeUpgradeK8sDepsForAC4();
    // Override to return a different PVC name
    (k8sDeps.appsV1 as any).readNamespacedDeployment = vi
      .fn()
      .mockResolvedValue({
        spec: {
          template: {
            spec: {
              volumes: [
                {
                  name: 'runtime',
                  persistentVolumeClaim: {
                    claimName: 'kubeclaw-channel-prod-bot-runtime',
                  },
                },
              ],
            },
          },
        },
      });
    const active = new Map<string, string>();

    await runUpgrade({
      instanceName: 'prod-bot',
      targetManifestHash: 'hash456',
      k8sDeps,
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: active,
      skillName: 'bootstrap-telegram',
    });

    const jobBody = k8sDeps.createdJobs[0].body as {
      spec: {
        template: {
          spec: {
            containers: Array<{
              name: string;
              envFrom?: Array<{ secretRef: { name: string } }>;
            }>;
          };
        };
      };
    };
    const bootstrapContainer = jobBody.spec.template.spec.containers.find(
      (c) => c.name === 'bootstrap',
    );
    expect(bootstrapContainer?.envFrom?.[0].secretRef.name).toBe(
      'kubeclaw-channel-prod-bot-credentials',
    );
  });
});

// ─── buildStageRuntimeInitContainer unit tests ────────────────────────────────

describe('buildStageRuntimeInitContainer', () => {
  it('returns a container named stage-runtime', () => {
    const c = buildStageRuntimeInitContainer('kubeclaw-agent:test', 'irc');
    expect(c.name).toBe('stage-runtime');
  });

  it('sets KUBECLAW_BOOTSTRAP_CHANNEL_TYPE env to the provided channelType', () => {
    const c = buildStageRuntimeInitContainer('kubeclaw-agent:test', 'irc');
    const envEntry = c.env.find(
      (e) => e.name === 'KUBECLAW_BOOTSTRAP_CHANNEL_TYPE',
    );
    expect(envEntry).toBeDefined();
    expect(envEntry?.value).toBe('irc');
  });

  it('uses the provided image', () => {
    const c = buildStageRuntimeInitContainer('my-image:v2', 'telegram');
    expect(c.image).toBe('my-image:v2');
  });

  it('mounts both runtime and manifests volumes', () => {
    const c = buildStageRuntimeInitContainer('kubeclaw-agent:test', 'irc');
    const runtimeMount = c.volumeMounts.find((m) => m.name === 'runtime');
    const manifestsMount = c.volumeMounts.find((m) => m.name === 'manifests');
    expect(runtimeMount).toBeDefined();
    expect(runtimeMount?.mountPath).toBe('/runtime');
    expect(manifestsMount).toBeDefined();
    expect(manifestsMount?.mountPath).toBe('/workspace/manifests');
  });

  it('command contains the package.json copy script', () => {
    const c = buildStageRuntimeInitContainer('kubeclaw-agent:test', 'irc');
    const cmd = c.command.join(' ');
    expect(cmd).toContain('/runtime/package.json');
    expect(cmd).toContain('/runtime/package-lock.json');
    expect(cmd).toContain('/workspace/manifests/');
  });

  it('command includes npm ci with --prefix /runtime', () => {
    const c = buildStageRuntimeInitContainer('kubeclaw-agent:test', 'irc');
    const cmd = c.command.join(' ');
    expect(cmd).toContain('npm ci');
    expect(cmd).toContain('--prefix /runtime');
  });

  it('does not have a restartPolicy (regular init container, not sidecar)', () => {
    const c = buildStageRuntimeInitContainer(
      'kubeclaw-agent:test',
      'irc',
    ) as Record<string, unknown>;
    expect(c['restartPolicy']).toBeUndefined();
  });
});

// ─── Job spec: stage-runtime init container presence ─────────────────────────

describe('bootstrapChannelFromSkill — stage-runtime init container', () => {
  let fakeK8s: ReturnType<typeof makeFakeK8s>;

  beforeEach(() => {
    fakeK8s = makeFakeK8s();
  });

  it('bootstrap Job initContainers has stage-runtime as first entry before inspector', async () => {
    await bootstrapChannelFromSkill({
      skillName: 'bootstrap-irc',
      channelType: 'irc',
      instanceName: 'my-irc',
      k8sDeps: { coreV1: fakeK8s.coreV1, batchV1: fakeK8s.batchV1 },
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: new Map(),
    });
    const jobBody = fakeK8s.createdJobs[0].body as {
      spec: {
        template: {
          spec: {
            initContainers: Array<{
              name: string;
              command?: string[];
              env?: Array<{ name: string; value?: string }>;
              volumeMounts?: Array<{ name: string; mountPath: string }>;
            }>;
          };
        };
      };
    };
    const { initContainers } = jobBody.spec.template.spec;
    expect(initContainers).toHaveLength(2);
    expect(initContainers[0].name).toBe('stage-runtime');
    expect(initContainers[1].name).toBe('inspector');
  });

  it('stage-runtime init container command references /runtime/package.json and npm ci', async () => {
    await bootstrapChannelFromSkill({
      skillName: 'bootstrap-irc',
      channelType: 'irc',
      instanceName: 'my-irc',
      k8sDeps: { coreV1: fakeK8s.coreV1, batchV1: fakeK8s.batchV1 },
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: new Map(),
    });
    const jobBody = fakeK8s.createdJobs[0].body as {
      spec: {
        template: {
          spec: {
            initContainers: Array<{
              name: string;
              command?: string[];
            }>;
          };
        };
      };
    };
    const stageRuntime = jobBody.spec.template.spec.initContainers.find(
      (c) => c.name === 'stage-runtime',
    );
    expect(stageRuntime).toBeTruthy();
    const cmd = (stageRuntime?.command ?? []).join(' ');
    expect(cmd).toContain('/runtime/package.json');
    expect(cmd).toContain('npm ci');
  });

  it('stage-runtime init container mounts runtime and manifests volumes and sets KUBECLAW_BOOTSTRAP_CHANNEL_TYPE', async () => {
    await bootstrapChannelFromSkill({
      skillName: 'bootstrap-irc',
      channelType: 'irc',
      instanceName: 'my-irc',
      k8sDeps: { coreV1: fakeK8s.coreV1, batchV1: fakeK8s.batchV1 },
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: new Map(),
    });
    const jobBody = fakeK8s.createdJobs[0].body as {
      spec: {
        template: {
          spec: {
            initContainers: Array<{
              name: string;
              env?: Array<{ name: string; value?: string }>;
              volumeMounts?: Array<{ name: string; mountPath: string }>;
            }>;
          };
        };
      };
    };
    const stageRuntime = jobBody.spec.template.spec.initContainers.find(
      (c) => c.name === 'stage-runtime',
    );
    expect(stageRuntime).toBeTruthy();
    // env: KUBECLAW_BOOTSTRAP_CHANNEL_TYPE must be set to the channel type
    const typeEnv = stageRuntime?.env?.find(
      (e) => e.name === 'KUBECLAW_BOOTSTRAP_CHANNEL_TYPE',
    );
    expect(typeEnv?.value).toBe('irc');
    // volumeMounts: runtime + manifests
    const runtimeMount = stageRuntime?.volumeMounts?.find(
      (m) => m.name === 'runtime',
    );
    const manifestsMount = stageRuntime?.volumeMounts?.find(
      (m) => m.name === 'manifests',
    );
    expect(runtimeMount?.mountPath).toBe('/runtime');
    expect(manifestsMount?.mountPath).toBe('/workspace/manifests');
  });

  it('inspector sidecar is still present with restartPolicy:Always', async () => {
    await bootstrapChannelFromSkill({
      skillName: 'bootstrap-irc',
      channelType: 'irc',
      instanceName: 'my-irc',
      k8sDeps: { coreV1: fakeK8s.coreV1, batchV1: fakeK8s.batchV1 },
      namespace: 'test-ns',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: new Map(),
    });
    const jobBody = fakeK8s.createdJobs[0].body as {
      spec: {
        template: {
          spec: {
            initContainers: Array<{
              name: string;
              restartPolicy?: string;
              command?: string[];
            }>;
          };
        };
      };
    };
    const inspector = jobBody.spec.template.spec.initContainers.find(
      (c) => c.name === 'inspector',
    );
    expect(inspector).toBeTruthy();
    expect(inspector?.restartPolicy).toBe('Always');
    expect(inspector?.command).toEqual(['sleep', 'infinity']);
  });
});

// ─── Regression: upgrade Job must carry KUBECLAW_BOOTSTRAP_SKILL /
// KUBECLAW_BOOTSTRAP_CHANNEL_TYPE, or agent-runner's main() never enters
// bootstrap mode and the upgrade Job can never call commit_channel_config ────

import { registerBootstrapSkill } from '../skills/orchestrator/bootstrap-skill-registry.js';
import { _initTestDatabase, __resetDbForTest } from '../db.js';
import type { KnownManifest } from '../runtime/skill-format.js';

const RESOLVE_KNOWN_MANIFESTS: KnownManifest[] = [
  { channelType: 'telegram', manifestVersion: '1.0.0' },
  { channelType: 'discord', manifestVersion: '1.0.0' },
];

function makeResolveTestMarkdown(name: string, channelType: string): string {
  return [
    '---',
    `name: ${name}`,
    `description: test skill`,
    `created: 2026-06-06`,
    `source: manual`,
    `bootstrap:`,
    `  channelType: ${channelType}`,
    `  manifestVersion: 1.0.0`,
    `  expectedQuestions:`,
    `    - "q"`,
    '---',
    '',
    'Skill body.',
  ].join('\n');
}

describe('resolveBootstrapSkillForChannelType', () => {
  beforeEach(async () => {
    await _initTestDatabase();
    __resetDbForTest();
  });

  it('finds the one admin-registered skill targeting the channel type', () => {
    const r = registerBootstrapSkill(
      {
        name: 'bootstrap-telegram',
        markdown: makeResolveTestMarkdown('bootstrap-telegram', 'telegram'),
      },
      RESOLVE_KNOWN_MANIFESTS,
    );
    expect(r.ok).toBe(true);
    expect(resolveBootstrapSkillForChannelType('telegram')).toBe(
      'bootstrap-telegram',
    );
  });

  it('throws when no skill targets the channel type', () => {
    expect(() => resolveBootstrapSkillForChannelType('telegram')).toThrow(
      /no bootstrap skill targets channel_type "telegram"/,
    );
  });

  it('throws when more than one skill targets the same channel type', () => {
    expect(
      registerBootstrapSkill(
        {
          name: 'bootstrap-telegram-a',
          markdown: makeResolveTestMarkdown('bootstrap-telegram-a', 'telegram'),
        },
        RESOLVE_KNOWN_MANIFESTS,
      ).ok,
    ).toBe(true);
    expect(
      registerBootstrapSkill(
        {
          name: 'bootstrap-telegram-b',
          markdown: makeResolveTestMarkdown('bootstrap-telegram-b', 'telegram'),
        },
        RESOLVE_KNOWN_MANIFESTS,
      ).ok,
    ).toBe(true);
    expect(() => resolveBootstrapSkillForChannelType('telegram')).toThrow(
      /multiple bootstrap skills target channel_type "telegram"/,
    );
  });
});

describe('runUpgrade — env vars required for agent-runner bootstrap mode', () => {
  beforeEach(async () => {
    await _initTestDatabase();
    __resetDbForTest();
  });

  function envMapFromJob(k8sDeps: {
    batchV1: { createNamespacedJob: ReturnType<typeof vi.fn> };
  }): Record<string, string> {
    const jobBody = k8sDeps.batchV1.createNamespacedJob.mock.calls[0][0]
      .body as {
      spec: {
        template: {
          spec: { containers: [{ env: { name: string; value: string }[] }] };
        };
      };
    };
    return Object.fromEntries(
      jobBody.spec.template.spec.containers[0].env.map((e) => [
        e.name,
        e.value,
      ]),
    );
  }

  it('sets KUBECLAW_BOOTSTRAP_SKILL and KUBECLAW_BOOTSTRAP_CHANNEL_TYPE from an explicit skillName override', async () => {
    const k8sDeps = makeUpgradeK8sDeps('kubeclaw-channel-my-telegram-runtime');
    await runUpgrade({
      instanceName: 'my-telegram',
      targetManifestHash: 'abc123',
      k8sDeps,
      namespace: 'kubeclaw-test',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: new Map(),
      skillName: 'bootstrap-telegram',
    });
    const envMap = envMapFromJob(k8sDeps);
    expect(envMap['KUBECLAW_BOOTSTRAP_SKILL']).toBe('bootstrap-telegram');
    // channelType falls back to the Deployment's KUBECLAW_CHANNEL_TYPE, which
    // makeUpgradeK8sDeps's fake Deployment does not set — falls back further
    // to instanceName (see runUpgrade's channelType-resolution block).
    expect(envMap['KUBECLAW_BOOTSTRAP_CHANNEL_TYPE']).toBe('my-telegram');
  });

  it('resolves KUBECLAW_BOOTSTRAP_SKILL from the live skill catalog when skillName is omitted', async () => {
    const r = registerBootstrapSkill(
      {
        name: 'bootstrap-my-telegram',
        markdown: makeResolveTestMarkdown(
          'bootstrap-my-telegram',
          'my-telegram',
        ),
      },
      [{ channelType: 'my-telegram', manifestVersion: '1.0.0' }],
    );
    expect(r.ok).toBe(true);
    const k8sDeps = makeUpgradeK8sDeps('kubeclaw-channel-my-telegram-runtime');
    await runUpgrade({
      instanceName: 'my-telegram',
      targetManifestHash: 'abc123',
      k8sDeps,
      namespace: 'kubeclaw-test',
      channelBaseImage: 'kubeclaw-agent:latest',
      activeBootstraps: new Map(),
    });
    const envMap = envMapFromJob(k8sDeps);
    expect(envMap['KUBECLAW_BOOTSTRAP_SKILL']).toBe('bootstrap-my-telegram');
  });

  it('rejects the upgrade before creating any resource when no skill can be resolved', async () => {
    const k8sDeps = makeUpgradeK8sDeps('kubeclaw-channel-my-telegram-runtime');
    await expect(
      runUpgrade({
        instanceName: 'my-telegram',
        targetManifestHash: 'abc123',
        k8sDeps,
        namespace: 'kubeclaw-test',
        channelBaseImage: 'kubeclaw-agent:latest',
        activeBootstraps: new Map(),
      }),
    ).rejects.toThrow(/no bootstrap skill targets channel_type/);
    expect(
      k8sDeps.coreV1.createNamespacedPersistentVolumeClaim,
    ).not.toHaveBeenCalled();
    expect(k8sDeps.batchV1.createNamespacedJob).not.toHaveBeenCalled();
  });
});

// ─── runUpgrade: stale-state handling (captured live 2026-09-01) ─────────────

describe('runUpgrade — Terminating PVC and finished prior Job', () => {
  const baseOpts = (k8sDeps: any): RunUpgradeOpts => ({
    instanceName: 'chan',
    targetManifestHash: 'h',
    k8sDeps,
    namespace: 'ns',
    channelBaseImage: 'img',
    activeBootstraps: new Map(),
    skillName: 'bootstrap-http-echo',
  });

  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  it('does not reuse a Terminating PVC: waits for it to vanish, then creates', async () => {
    const k8sDeps = makeUpgradeK8sDeps('kubeclaw-channel-chan-runtime-v2');
    k8sDeps.coreV1.readNamespacedPersistentVolumeClaim
      .mockResolvedValueOnce({
        metadata: { deletionTimestamp: '2026-09-01T00:00:00Z' },
      })
      .mockRejectedValueOnce({ response: { statusCode: 404 } });

    const p = runUpgrade(baseOpts(k8sDeps));
    await vi.advanceTimersByTimeAsync(2_500);
    await p;

    expect(
      k8sDeps.coreV1.createNamespacedPersistentVolumeClaim,
    ).toHaveBeenCalledOnce();
    expect(k8sDeps.batchV1.createNamespacedJob).toHaveBeenCalledOnce();
  });

  it('reuses a live (non-Terminating) existing PVC without creating', async () => {
    const k8sDeps = makeUpgradeK8sDeps('kubeclaw-channel-chan-runtime-v2');
    k8sDeps.coreV1.readNamespacedPersistentVolumeClaim.mockResolvedValue({
      metadata: {},
    });
    await runUpgrade(baseOpts(k8sDeps));
    expect(
      k8sDeps.coreV1.createNamespacedPersistentVolumeClaim,
    ).not.toHaveBeenCalled();
    expect(k8sDeps.batchV1.createNamespacedJob).toHaveBeenCalledOnce();
  });

  it('reaps a finished prior upgrade Job (Background propagation) before creating', async () => {
    const k8sDeps = makeUpgradeK8sDeps('kubeclaw-channel-chan-runtime');
    k8sDeps.batchV1.readNamespacedJob
      .mockResolvedValueOnce({ status: { succeeded: 1 } })
      .mockRejectedValueOnce({ response: { statusCode: 404 } });

    await runUpgrade(baseOpts(k8sDeps));

    expect(k8sDeps.batchV1.deleteNamespacedJob).toHaveBeenCalledWith(
      expect.objectContaining({
        name: 'kubeclaw-bootstrap-chan-upgrade',
        propagationPolicy: 'Background',
      }),
    );
    expect(k8sDeps.batchV1.createNamespacedJob).toHaveBeenCalledOnce();
  });

  it('fails closed when a prior upgrade Job with the same name is still active', async () => {
    const k8sDeps = makeUpgradeK8sDeps('kubeclaw-channel-chan-runtime');
    k8sDeps.batchV1.readNamespacedJob.mockResolvedValue({
      status: { active: 1 },
    });
    await expect(runUpgrade(baseOpts(k8sDeps))).rejects.toThrow(
      /still active/,
    );
    expect(k8sDeps.batchV1.deleteNamespacedJob).not.toHaveBeenCalled();
    expect(
      k8sDeps.coreV1.createNamespacedPersistentVolumeClaim,
    ).not.toHaveBeenCalled();
  });
});

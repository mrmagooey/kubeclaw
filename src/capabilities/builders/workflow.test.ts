import { describe, it, expect, vi } from 'vitest';
import { parseAllDocuments } from 'yaml';

vi.mock('../../config.js', () => ({
  KUBECLAW_NAMESPACE: 'kubeclaw',
}));

import { buildWorkflowYaml } from './workflow.js';

describe('buildWorkflowYaml', () => {
  it('renders a basic workflow capability', () => {
    const yaml = buildWorkflowYaml({
      kind: 'workflow',
      name: 'dag-runner',
      image: 'kubeclaw-workflow-engine:latest',
      port: 3000,
    });
    expect(yaml).toContain('name: kubeclaw-cap-dag-runner');
    expect(yaml).toContain('containerPort: 3000');
    expect(yaml).toContain('kubeclaw-component: capability-workflow');
  });

  it('defaults the port to 3000 when unset', () => {
    const yaml = buildWorkflowYaml({
      kind: 'workflow',
      name: 'dag-runner',
      image: 'kubeclaw-workflow-engine:latest',
    });
    expect(yaml).toContain('containerPort: 3000');
  });

  it('forwards env and image to the rendered Deployment', () => {
    const yaml = buildWorkflowYaml({
      kind: 'workflow',
      name: 'dag-runner',
      image: 'kubeclaw-workflow-engine:latest',
      env: { NODE_OPTIONS: '--max-old-space-size=512' },
    });
    expect(yaml).toContain('image: kubeclaw-workflow-engine:latest');
    expect(yaml).toContain('name: NODE_OPTIONS');
    expect(yaml).toContain('value: "--max-old-space-size=512"');
  });

  it('parses to a valid Deployment + Service structure', () => {
    const yaml = buildWorkflowYaml({
      kind: 'workflow',
      name: 'dag-runner',
      image: 'kubeclaw-workflow-engine:latest',
    });
    const docs = parseAllDocuments(yaml).map((d) => d.toJSON());
    const kinds = docs.map((d) => d.kind);
    expect(kinds).toEqual(expect.arrayContaining(['Deployment', 'Service']));
    const dep = docs.find((d) => d.kind === 'Deployment');
    expect(dep.metadata.name).toBe('kubeclaw-cap-dag-runner');
    expect(dep.metadata.labels['kubeclaw-component']).toBe(
      'capability-workflow',
    );
    const svc = docs.find((d) => d.kind === 'Service');
    expect(svc.metadata.name).toBe('kubeclaw-cap-dag-runner');
  });

  it('mounts a PVC when storage is requested', () => {
    const yaml = buildWorkflowYaml({
      kind: 'workflow',
      name: 'stateful-dag',
      image: 'kubeclaw-workflow-engine:latest',
      storage: { sizeGi: 5, mountPath: '/data' },
    });
    expect(yaml).toContain('kind: PersistentVolumeClaim');
    expect(yaml).toContain('storage: 5Gi');
    expect(yaml).toContain('mountPath: /data');
  });
});

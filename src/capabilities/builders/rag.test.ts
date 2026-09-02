import { describe, it, expect, vi } from 'vitest';
import { parseAllDocuments } from 'yaml';

vi.mock('../../config.js', () => ({ KUBECLAW_NAMESPACE: 'kubeclaw' }));

import { buildYaml } from './index.js';
import type { RagCapabilitySpec } from '../types.js';

const base: RagCapabilitySpec = {
  kind: 'rag',
  backend: 'qdrant',
  name: 'main-rag',
  image: 'qdrant/qdrant:latest',
};

describe('generic rag builder', () => {
  it('renders Deployment, Service, and PVC with the RAG storage default', () => {
    const yaml = buildYaml(base);
    expect(yaml).toContain('kind: Deployment');
    expect(yaml).toContain('kind: Service');
    expect(yaml).toContain('kind: PersistentVolumeClaim');
    expect(yaml).toContain('storage: 20Gi');
    expect(yaml).toContain('mountPath: /qdrant/storage');
    expect(yaml).toContain('containerPort: 6333');
  });

  it('parses to exactly Deployment + Service + PVC', () => {
    const docs = parseAllDocuments(buildYaml(base)).map((d) => d.toJSON());
    expect(docs.map((d) => d.kind).sort()).toEqual(
      ['Deployment', 'PersistentVolumeClaim', 'Service'].sort(),
    );
  });

  it('honours an explicit port and storage', () => {
    const yaml = buildYaml({
      ...base,
      backend: 'weaviate',
      port: 8080,
      storage: { sizeGi: 5, mountPath: '/data' },
    });
    expect(yaml).toContain('containerPort: 8080');
    expect(yaml).toContain('storage: 5Gi');
    expect(yaml).toContain('mountPath: /data');
  });

  it('applies SP1 probe + podSecurity fields', () => {
    const yaml = buildYaml({
      ...base,
      probe: { type: 'tcp', port: 6333 },
      podSecurity: { fsGroup: 1000 },
    });
    expect(yaml).toContain('tcpSocket:');
    expect(yaml).toContain('fsGroup: 1000');
  });
  // Regression: qdrant:latest is published with USER_ID=0, so /qdrant is
  // root-owned and ./snapshots is not pre-created. The builder defaults the
  // container to runAsUser 1000, so Qdrant panicked with PermissionDenied on
  // ./snapshots/tmp and the pod never became Ready. Verified directly against
  // the image: non-root without this env panics, with it HTTP listens on 6333.
  it('points Qdrant snapshots inside the PVC mount so a non-root pod can start', () => {
    const yaml = buildYaml(base);
    expect(yaml).toContain('QDRANT__STORAGE__SNAPSHOTS_PATH');
    expect(yaml).toContain('/qdrant/storage/snapshots');
  });

  it('tracks a custom storage mountPath and lets spec.env override the default', () => {
    const yaml = buildYaml({
      ...base,
      storage: { sizeGi: 5, mountPath: '/data' },
    });
    expect(yaml).toContain('/data/snapshots');

    const overridden = buildYaml({
      ...base,
      env: { QDRANT__STORAGE__SNAPSHOTS_PATH: '/custom/snaps' },
    });
    expect(overridden).toContain('/custom/snaps');
  });
});

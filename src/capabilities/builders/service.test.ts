import { describe, it, expect } from 'vitest';
import { buildYaml } from './index.js';

describe('service builder', () => {
  it('renders a Deployment and Service on port 8080 with /healthz by default', () => {
    const y = buildYaml({ name: 'rag', kind: 'service', image: 'x/rag:1' });
    expect(y).toContain('kubeclaw-cap-rag');
    expect(y).toContain('containerPort: 8080');
    expect(y).toContain('path: /healthz');
    expect(y).toContain('component: capability-service');
  });
  it('honours port and probe overrides', () => {
    const y = buildYaml({
      name: 's',
      kind: 'service',
      image: 'i',
      port: 50051,
      probe: { type: 'tcp' },
    });
    expect(y).toContain('containerPort: 50051');
    expect(y).toContain('tcpSocket');
  });
});

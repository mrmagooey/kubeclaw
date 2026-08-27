import { describe, it, expect } from 'vitest';
import { buildHookYaml } from './hook.js';
import type { HookCapabilitySpec } from '../types.js';

const base: HookCapabilitySpec = {
  kind: 'hook',
  name: 'guard',
  image: 'example/guard:1',
  hookPoints: ['tool.pre'],
};

describe('buildHookYaml', () => {
  it('renders a Deployment + Service on the default port 8080', () => {
    const yaml = buildHookYaml(base);
    expect(yaml).toContain('kind: Deployment');
    expect(yaml).toContain('kind: Service');
    expect(yaml).toContain('containerPort: 8080');
    expect(yaml).toContain('kubeclaw-component: capability-hook');
    expect(yaml).toContain('kubeclaw/capability: guard');
  });

  it('honours an explicit port', () => {
    expect(buildHookYaml({ ...base, port: 9999 })).toContain(
      'containerPort: 9999',
    );
  });
});

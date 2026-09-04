import type { CapabilitySpec } from '../types.js';
import { buildMcpYaml } from './mcp.js';
import { buildHttpYaml } from './http.js';
import { buildWorkflowYaml } from './workflow.js';
import { buildHookYaml } from './hook.js';
import { buildServiceYaml } from './service.js';

export function buildYaml(spec: CapabilitySpec): string {
  switch (spec.kind) {
    case 'mcp':
      return buildMcpYaml(spec);
    case 'http':
      return buildHttpYaml(spec);
    case 'service':
      return buildServiceYaml(spec);
    case 'workflow':
      return buildWorkflowYaml(spec);
    case 'hook':
      return buildHookYaml(spec);
    default: {
      const _exhaustive: never = spec;
      void _exhaustive;
      throw new Error('Unknown capability kind');
    }
  }
}

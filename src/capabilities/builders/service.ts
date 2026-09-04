import { KUBECLAW_NAMESPACE } from '../../config.js';
import type { ServiceCapabilitySpec } from '../types.js';
import { renderDeploymentAndService, deploymentName } from './common.js';

export const SERVICE_DEFAULT_PORT = 8080;
export const SERVICE_DEFAULT_HEALTH_PATH = '/healthz';

export function buildServiceYaml(spec: ServiceCapabilitySpec): string {
  return renderDeploymentAndService({
    name: deploymentName(spec.name),
    namespace: KUBECLAW_NAMESPACE,
    component: 'capability-service',
    image: spec.image,
    port: spec.port ?? SERVICE_DEFAULT_PORT,
    env: spec.env ?? {},
    envFromSecrets: spec.envFromSecrets,
    command: spec.command,
    args: spec.args,
    resources: spec.resources,
    healthPath: spec.healthPath ?? SERVICE_DEFAULT_HEALTH_PATH,
    storage: spec.storage,
    probe: spec.probe,
    scheduling: spec.scheduling,
    podSecurity: spec.podSecurity,
    capabilityName: spec.name,
  });
}

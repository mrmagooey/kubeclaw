import { KUBECLAW_NAMESPACE } from '../config.js';
import { jobRunner } from '../k8s/job-runner.js';
import { logger } from '../logger.js';
import { buildYaml } from './builders/index.js';
import { deploymentName } from './builders/common.js';
import type { CapabilitySpec } from './types.js';
import { getScope } from '../per-group-capabilities/types.js';

/**
 * Apply (create or replace) a capability's K8s resources.
 */
export async function applySpec(spec: CapabilitySpec): Promise<void> {
  const yaml = buildYaml(spec);
  await jobRunner.applyYamlToK8s(yaml);
  logger.info(
    { name: spec.name, kind: spec.kind },
    'Capability resources applied',
  );
}

/**
 * Delete a capability's K8s resources. Idempotent.
 */
export async function deleteSpec(spec: CapabilitySpec): Promise<void> {
  const dep = deploymentName(spec.name);
  // All capability resources live in KUBECLAW_NAMESPACE. If a future kind
  // ever supports cross-namespace deployment, derive `ns` from the spec.
  const ns = KUBECLAW_NAMESPACE;
  try {
    await jobRunner.deleteDeployment(dep, ns);
  } catch (err) {
    logger.warn({ err, dep, ns }, 'Failed to delete Deployment');
  }
  try {
    await jobRunner.deleteService(dep, ns);
  } catch (err) {
    logger.warn({ err, dep, ns }, 'Failed to delete Service');
  }
  // RAG kinds always render a PVC (the builders default storage when the spec
  // doesn't declare it); all other kinds (mcp/http/transcription) only when
  // the spec explicitly declares storage.
  const hasPvc = spec.kind === 'rag' || !!spec.storage;
  if (hasPvc) {
    try {
      await jobRunner.deletePersistentVolumeClaim(`${dep}-data`, ns);
    } catch (err) {
      logger.warn({ err, dep, ns }, 'Failed to delete PVC');
    }
  }
  logger.info({ name: spec.name, kind: spec.kind }, 'Capability removed');
}

/**
 * Reconcile DB-declared capabilities against Kubernetes on startup.
 *
 * Group-scoped specs are skipped here for the same reason installCapability()
 * skips them: they are one-instance-per-group and owned by
 * src/per-group-capabilities/, not a single cluster Deployment. Without this
 * filter, restarting the orchestrator after a group-scoped capability was
 * ever registered would recreate a bogus cluster Deployment for it.
 */
export async function reconcileAllOnStartup(
  specs: CapabilitySpec[],
): Promise<void> {
  for (const spec of specs) {
    if (getScope(spec) !== 'cluster') continue;
    try {
      await applySpec(spec);
    } catch (err) {
      logger.error(
        { err, name: spec.name, kind: spec.kind },
        'Failed to reconcile capability on startup',
      );
    }
  }
}

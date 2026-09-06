import { getRedisClient, getControlChannel } from '../k8s/redis-client.js';
import { logger } from '../logger.js';
import {
  setCapability,
  getCapability,
  getAllCapabilities,
  deleteCapability as dbDelete,
} from './db.js';
import { applySpec, deleteSpec, reconcileAllOnStartup } from './reconciler.js';
import { getMcpEntriesAsync } from './client.js';
import type {
  CapabilitySpec,
  CapabilityKind,
  CapabilityDiscoveryEntry,
} from './types.js';
import { HOOK_POINTS, SERVICE_RPCS } from './types.js';
import { deploymentName } from './builders/common.js';
import { getScope } from '../per-group-capabilities/types.js';
const KNOWN_CHANNELS = [
  'http',
  'telegram',
  'discord',
  'slack',
  'whatsapp',
  'irc',
  'signal',
  'gmail',
  'oauth-webchat',
];

const MCP_DEFAULT_PORT = 3000;
const HTTP_DEFAULT_PORT = 8080;
const SERVICE_DEFAULT_PORT = 8080;
const WORKFLOW_DEFAULT_PORT = 3000;
const HOOK_DEFAULT_PORT = 8080;

function defaultPort(spec: CapabilitySpec): number {
  switch (spec.kind) {
    case 'mcp':
      return spec.port ?? MCP_DEFAULT_PORT;
    case 'http':
      return spec.port ?? HTTP_DEFAULT_PORT;
    case 'service':
      return spec.port ?? SERVICE_DEFAULT_PORT;
    case 'workflow':
      return spec.port ?? WORKFLOW_DEFAULT_PORT;
    case 'hook':
      return spec.port ?? HOOK_DEFAULT_PORT;
  }
}

function endpointFor(spec: CapabilitySpec): string {
  const scheme = spec.endpointScheme ?? 'http';
  return `${scheme}://${deploymentName(spec.name)}:${defaultPort(spec)}`;
}

export function specToDiscoveryEntry(
  spec: CapabilitySpec,
): CapabilityDiscoveryEntry {
  const endpoint = endpointFor(spec);
  switch (spec.kind) {
    case 'mcp':
      return {
        name: spec.name,
        kind: 'mcp',
        endpoint,
        kindMetadata: {
          path: spec.path ?? '/mcp',
          allowedTools: spec.allowedTools,
        },
      };
    case 'http':
      return {
        name: spec.name,
        kind: 'http',
        endpoint,
        kindMetadata: {},
      };
    case 'service':
      return {
        name: spec.name,
        kind: 'service',
        endpoint,
        kindMetadata: {
          rpcs: spec.rpcs ?? ['preprocess'],
          effect: spec.effect ?? 'augment',
          order: spec.order ?? 100,
        },
      };
    case 'workflow':
      return {
        name: spec.name,
        kind: 'workflow',
        endpoint,
        kindMetadata: {},
      };
    case 'hook':
      return {
        name: spec.name,
        kind: 'hook',
        endpoint,
        kindMetadata: {
          hookPoints: spec.hookPoints,
          order: spec.order ?? 0,
          failurePolicy: spec.failurePolicy ?? 'fail',
          timeoutMs: Math.min(spec.timeoutMs ?? 3000, 10_000),
          path: spec.path ?? '/hook',
          ...(spec.tools ? { tools: spec.tools } : {}),
        },
      };
  }
}

export function listCapabilities(): CapabilitySpec[] {
  return getAllCapabilities();
}

export function getCapabilityByName(name: string): CapabilitySpec | undefined {
  return getCapability(name);
}

export function listCapabilitiesByKind(kind: CapabilityKind): CapabilitySpec[] {
  return getAllCapabilities().filter((c) => c.kind === kind);
}

export function getEntriesForChannel(
  channelName: string,
): CapabilityDiscoveryEntry[] {
  return getAllCapabilities()
    .filter((c) => !c.channels?.length || c.channels.includes(channelName))
    .map(specToDiscoveryEntry);
}

/**
 * A service with an rpc outside SERVICE_RPCS or an unknown effect deploys a
 * pod that is silently skipped by every dispatch site (buildDefaultPreprocessors /
 * postTurnToServices filter on `rpcs.includes(...)`). Catch that at
 * registration instead of leaving the operator to notice a pod that never fires.
 */
function assertValidService(spec: CapabilitySpec): void {
  if (spec.kind !== 'service') return;
  const unknownRpcs = (spec.rpcs ?? []).filter(
    (r) => !(SERVICE_RPCS as readonly string[]).includes(r),
  );
  if (unknownRpcs.length > 0) {
    throw new Error(
      `Service '${spec.name}' is invalid: unknown rpcs ${unknownRpcs
        .map((r) => `'${r}'`)
        .join(', ')}. Known rpcs: ${SERVICE_RPCS.join(', ')}.`,
    );
  }
  if (
    spec.effect !== undefined &&
    !['transform', 'augment'].includes(spec.effect)
  ) {
    throw new Error(
      `Service '${spec.name}' is invalid: 'effect' must be 'transform' or 'augment'.`,
    );
  }
}

/**
 * A hook that subscribes to nothing, or to a mistyped point, deploys a pod
 * that passes health probes yet is silently skipped by every dispatch site
 * (the dispatcher now lives in kubeclaw-channel-template's channel-runner.ts,
 * not this repo). Catch that at registration instead of leaving
 * the operator to notice a container that never fires. `timeoutMs` is
 * deliberately not validated here — out-of-range values are clamped by
 * `specToDiscoveryEntry`, per spec.
 */
function assertValidHook(spec: CapabilitySpec): void {
  if (spec.kind !== 'hook') return;
  if (!Array.isArray(spec.hookPoints) || spec.hookPoints.length === 0) {
    throw new Error(
      `Hook '${spec.name}' is invalid: 'hookPoints' must be a non-empty array of ` +
        `known points (${HOOK_POINTS.join(', ')}).`,
    );
  }
  const unknown = spec.hookPoints.filter(
    (p) => !(HOOK_POINTS as readonly string[]).includes(p),
  );
  if (unknown.length > 0) {
    throw new Error(
      `Hook '${spec.name}' is invalid: unknown hookPoints ${unknown
        .map((p) => `'${p}'`)
        .join(', ')}. Known points: ${HOOK_POINTS.join(', ')}.`,
    );
  }
  if (spec.tools && spec.tools.length === 0) {
    throw new Error(
      `Hook '${spec.name}' is invalid: 'tools' is an empty array, which hooks nothing. ` +
        'Omit `tools` to use the default scope rule, or list at least one tool name.',
    );
  }
}

export async function installCapability(spec: CapabilitySpec): Promise<void> {
  assertValidHook(spec);
  assertValidService(spec);
  setCapability(spec);
  // Group-scoped capabilities are one-instance-per-group, deployed on demand
  // by src/per-group-capabilities/ — never as a single cluster Deployment.
  // Registering them here (setCapability + notify) is still required so the
  // per-group reconciler can discover and scale them; applying K8s resources
  // for them is not.
  if (getScope(spec) === 'cluster') {
    await applySpec(spec);
  }
  logger.info(
    { name: spec.name, kind: spec.kind, image: spec.image },
    'Capability installed',
  );
  await notifyAllChannels();
}

export async function removeCapability(name: string): Promise<void> {
  const spec = getCapability(name);
  if (!spec) {
    logger.warn({ name }, 'removeCapability: no such capability');
    return;
  }
  // Mirror of installCapability's gate: group-scoped specs never had cluster
  // K8s resources created for them, so there is nothing here to delete.
  if (getScope(spec) === 'cluster') {
    await deleteSpec(spec);
  }
  dbDelete(name);
  logger.info({ name }, 'Capability removed');
  await notifyAllChannels(spec.channels ?? []);
}

/**
 * Publish the per-channel capability set to each known channel pod's
 * control channel. Phase 4 retires the legacy `mcp_update` alias.
 */
export async function notifyAllChannels(
  extraChannels: string[] = [],
): Promise<void> {
  const redis = getRedisClient();
  const all = getAllCapabilities();

  // Determine the union of channel names referenced by ACL'd specs;
  // also broadcast to known channels for unrestricted entries.
  // Always include KNOWN_CHANNELS so that removals (leaving an empty list)
  // still reach all channel pods.
  // extraChannels covers non-standard names whose spec was just removed.
  const targeted = new Set<string>([...KNOWN_CHANNELS, ...extraChannels]);
  for (const spec of all) {
    if (spec.channels?.length) {
      for (const c of spec.channels) targeted.add(c);
    }
  }

  // Publish to all targeted channels concurrently — serial awaits would
  // queue behind any blocking XREAD on the same client connection and add
  // multiple seconds of latency per install/remove operation.
  await Promise.all(
    [...targeted].map(async (channelName) => {
      // Non-MCP entries from the existing sync registry path (service, http).
      const nonMcp = getEntriesForChannel(channelName).filter(
        (e) => e.kind !== 'mcp',
      );
      // MCP entries (cluster + group) from the async aggregator.
      const mcp = await getMcpEntriesAsync(channelName, undefined);
      const entries = [...nonMcp, ...mcp];
      const payload = JSON.stringify({
        command: 'capabilities_update',
        capabilities: JSON.stringify(entries),
      });
      await redis.publish(getControlChannel(channelName), payload);
      logger.debug(
        { channel: channelName, count: entries.length },
        'Published capabilities_update',
      );
    }),
  );
}

export async function startCapabilitySubsystem(): Promise<void> {
  await reconcileAllOnStartup(getAllCapabilities());
  await notifyAllChannels();
}

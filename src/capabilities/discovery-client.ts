import { randomUUID } from 'crypto';
import {
  getRedisClient,
  getDiscoveryRequestStream,
  getDiscoveryResponseKey,
} from '../k8s/redis-client.js';
import { logger } from '../logger.js';
import type { CapabilityDiscoveryEntry } from './types.js';

const DEFAULT_TIMEOUT_MS = 35_000;

export type GroupCapabilityResolveResult =
  | { endpoint: string; token?: string }
  | { error: string };

export async function requestGroupCapability(
  capability: string,
  groupFolder: string,
  timeoutMs: number = DEFAULT_TIMEOUT_MS,
): Promise<GroupCapabilityResolveResult> {
  const requestId = randomUUID();
  const client = getRedisClient();
  const stream = getDiscoveryRequestStream();
  const responseStream = getDiscoveryResponseKey(requestId);

  logger.info(
    { capability, group: groupFolder, requestId },
    'discovery_client_request',
  );
  await client.xadd(
    stream,
    '*',
    'requestId',
    requestId,
    'capability',
    capability,
    'group',
    groupFolder,
  );

  const start = Date.now();
  const deadline = start + timeoutMs;
  while (Date.now() < deadline) {
    const block = Math.max(100, Math.min(5000, deadline - Date.now()));
    const res = (await client.xread(
      'BLOCK',
      block,
      'STREAMS',
      responseStream,
      '0',
    )) as [string, [string, string[]][]][] | null;
    if (res && res.length > 0) {
      const [, messages] = res[0];
      const raw = messages[0][1];
      const fields: Record<string, string> = {};
      for (let i = 0; i < raw.length; i += 2) fields[raw[i]] = raw[i + 1];
      const entries = JSON.parse(fields.result) as CapabilityDiscoveryEntry[];
      if (entries.length === 0) {
        return { error: 'empty discovery response' };
      }
      const entry = entries[0];
      const duration_ms = Date.now() - start;
      logger.info(
        { capability, group: groupFolder, state: entry.state, duration_ms },
        'discovery_client_response',
      );
      if (entry.state === 'failed') {
        return { error: entry.error ?? 'failed' };
      }
      if (entry.kind !== 'mcp-group' && 'endpoint' in entry && entry.endpoint) {
        // token is only present on the mcp member (set by the group-scoped resolve path)
        const token = entry.kind === 'mcp' ? entry.token : undefined;
        return { endpoint: entry.endpoint, token };
      }
      return { error: 'response missing endpoint' };
    }
  }
  return { error: `discovery timeout after ${timeoutMs}ms` };
}

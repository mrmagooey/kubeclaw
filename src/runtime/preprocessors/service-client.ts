import { createClient, type Client } from '@connectrpc/connect';
import { createConnectTransport } from '@connectrpc/connect-node';
import { CapabilityService } from '../../gen/kubeclaw/capability/v1/capability_pb.js';
import { getServiceEntries } from '../../capabilities/client.js';
import { logger } from '../../logger.js';

export type CapabilityClient = Client<typeof CapabilityService>;

const cache = new Map<string, CapabilityClient>();

export function capabilityClientFor(endpoint: string): CapabilityClient {
  let c = cache.get(endpoint);
  if (!c) {
    c = createClient(
      CapabilityService,
      createConnectTransport({ baseUrl: endpoint, httpVersion: '1.1' }),
    );
    cache.set(endpoint, c);
  }
  return c;
}

export function resetCapabilityClients(): void {
  cache.clear();
}

/** Fan out PostTurn to every service that declares it. Fire-and-forget, non-fatal. */
export async function postTurnToServices(
  channel: string,
  groupFolder: string,
  userMessage: string,
  agentResponse: string,
  clientFor: (endpoint: string) => CapabilityClient = capabilityClientFor,
): Promise<void> {
  const targets = getServiceEntries(channel).filter((e) =>
    e.kindMetadata.rpcs.includes('post_turn'),
  );
  await Promise.all(
    targets.map(async (e) => {
      try {
        await clientFor(e.endpoint).postTurn({
          groupFolder,
          userMessage,
          agentResponse,
          channel,
        });
      } catch (err) {
        logger.warn({ err, capability: e.name }, 'PostTurn failed; continuing');
      }
    }),
  );
}

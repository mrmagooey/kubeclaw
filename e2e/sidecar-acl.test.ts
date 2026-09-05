/**
 * Sidecar ACL E2E Integration Tests
 *
 * Core-owned slice of the former sidecar-acl.test.ts: only the tool-pod ACL
 * scenario, which drives src/k8s/acl-manager.ts (createToolPodACL) —
 * orchestrator-owned code that creates a per-tool-job Redis ACL user. The
 * rest of the original file (generic Redis ACL infrastructure/lifecycle
 * tests, follow-up message flow, key isolation) exercised the credential
 * broker's Redis usage and moved to kubeclaw-infra, which kept its own copy
 * of this file minus this describe block.
 */
import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import {
  isKubernetesAvailable,
  getSharedRedis,
  getRedisUrlForTests,
} from './setup.js';

describe('Sidecar ACL E2E Tests', () => {
  let redis: Awaited<ReturnType<typeof getSharedRedis>> | null = null;

  beforeAll(async () => {
    try {
      if (isKubernetesAvailable()) {
        redis = getSharedRedis();
      }
    } catch {
      // redis stays null
    }
  });

  describe('Tool pod ACLs (createToolPodACL)', () => {
    // Track created ACL username for cleanup
    let createdUsername: string | null = null;

    afterAll(async () => {
      // Best-effort cleanup of the stool-* ACL user created during this describe
      if (createdUsername && redis) {
        try {
          await redis.acl('DELUSER', createdUsername);
        } catch {
          // ignore — user may already be gone
        }
      }
    });

    it('scopes the user to exactly its own toolcalls/toolresults streams', async () => {
      if (!redis) {
        console.warn('[sidecar-acl] Redis unavailable — Tool pod ACL test skipped');
        return;
      }

      const { getACLManager, resetACLManager } = await import('../src/k8s/acl-manager.js');

      // Reset any cached singleton so a fresh manager is created below.
      resetACLManager();
      const manager = getACLManager();

      // RedisACLManager.ensureConnection() reads REDIS_ADMIN_PASSWORD and
      // REDIS_USERNAME from src/config.ts module-level constants, which are
      // captured at first import. In the e2e environment REDIS_URL carries the
      // admin credentials (e.g. redis://orchestrator:pwd@host:port) but
      // REDIS_ADMIN_PASSWORD is not set separately. Inject the already-connected
      // shared admin Redis directly so the manager skips ensureConnection.
      (manager as any).redis = redis;
      (manager as any).initialized = true;

      const creds = await manager.createToolPodACL(
        'kubeclaw-stool-e2e-mytool',
        'agent-e2e-1',
        'mytool',
        'e2e-group',
        120,
      );

      createdUsername = creds.username;

      const { Redis } = await import('ioredis');
      const redisUrlForManager = getRedisUrlForTests();
      const url = new URL(redisUrlForManager);
      const client = new Redis({
        host: url.hostname,
        port: parseInt(url.port || '6379', 10),
        username: creds.username,
        password: creds.password,
        maxRetriesPerRequest: 1,
        lazyConnect: true,
      });
      await client.connect();

      try {
        // Allowed: write own toolresults stream
        await expect(
          client.xadd('kubeclaw:toolresults:agent-e2e-1:mytool', '*', 'k', 'v'),
        ).resolves.toBeTruthy();

        // Denied: another agent job's stream
        await expect(
          client.xadd('kubeclaw:toolresults:other-agent:mytool', '*', 'k', 'v'),
        ).rejects.toThrow(/NOPERM/i);

        // Denied: writing the toolcalls stream (read-only)
        await expect(
          client.xadd('kubeclaw:toolcalls:agent-e2e-1:mytool', '*', 'k', 'v'),
        ).rejects.toThrow(/NOPERM/i);

        // Denied: pub/sub
        await expect(
          client.publish('kubeclaw:messages:e2e-group', 'hi'),
        ).rejects.toThrow(/NOPERM/i);
      } finally {
        client.disconnect();
        await redis.del('kubeclaw:toolresults:agent-e2e-1:mytool');
      }
    });
  });
});

import { describe, it, expect, vi, beforeEach } from 'vitest';
import { fromJson } from '@bufbuild/protobuf';
import { ControlMessageSchema } from './gen/kubeclaw/channel/v1/control_pb.js';

const mockPublish = vi.fn();
// publishControlCommand's only Redis call is client.publish(...), so mock
// getRedisClient the same way src/k8s/ipc-redis.test.ts does — no new
// dependency, no ioredis-mock package needed.
vi.mock('./k8s/redis-client.js', async (importOriginal) => {
  const actual = await importOriginal<typeof import('./k8s/redis-client.js')>();
  return {
    ...actual,
    getRedisClient: vi.fn(() => ({ publish: mockPublish })),
  };
});

beforeEach(() => mockPublish.mockClear());

describe('run_task wire shape', () => {
  it('publishControlCommand writes a JSON body parseable back into ControlMessageSchema', async () => {
    const { publishControlCommand } = await import('./k8s/ipc-redis.js');
    await publishControlCommand('http', {
      command: 'run_task',
      taskId: 't1',
      groupFolder: 'main',
      chatJid: 'http:alice',
      prompt: 'daily digest',
      contextMode: 'isolated',
    });
    const [channel, body] = mockPublish.mock.calls[0];
    expect(channel).toBe('kubeclaw:control:http');
    const parsed = fromJson(ControlMessageSchema, JSON.parse(body), {
      ignoreUnknownFields: false,
    });
    expect(parsed.taskId).toBe('t1');
  });
});

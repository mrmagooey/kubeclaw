import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

const mockPublish = vi.fn();
const mockXRead = vi.fn();
const mockXRange = vi.fn();
const mockXDel = vi.fn();
const mockConnect = vi.fn();
const mockDisconnect = vi.fn();
const mockOn = vi.fn();

vi.mock('redis', () => ({
  createClient: vi.fn(() => ({
    connect: mockConnect,
    disconnect: mockDisconnect,
    publish: mockPublish,
    xRead: mockXRead,
    xRange: mockXRange,
    xDel: mockXDel,
    on: mockOn,
    isOpen: true,
  })),
}));

import RedisIPCClient from './ipc-client.js';

const REDIS_URL = 'redis://localhost:6379';
const GROUP = 'test-group';
const JID = 'test-jid';
const JOB_ID = 'job-1';

describe('RedisIPCClient', () => {
  let client: RedisIPCClient;

  beforeEach(() => {
    vi.clearAllMocks();
    client = new RedisIPCClient(REDIS_URL, GROUP, JID, true, JOB_ID);
  });

  it('connect calls redis.connect', async () => {
    await client.connect();
    expect(mockConnect).toHaveBeenCalledOnce();
  });

  it('connect does not reconnect when already connected', async () => {
    await client.connect();
    await client.connect();
    expect(mockConnect).toHaveBeenCalledOnce();
  });

  it('sendMessage publishes to the messages channel', async () => {
    await client.connect();
    await client.sendMessage('hello');
    expect(mockPublish).toHaveBeenCalledOnce();
    const [channel, payload] = mockPublish.mock.calls[0];
    expect(channel).toBe(`kubeclaw:messages:${GROUP}`);
    const data = JSON.parse(payload);
    expect(data.type).toBe('message');
    expect(data.text).toBe('hello');
  });

  it('sendTaskRequest publishes to the tasks channel', async () => {
    await client.connect();
    await client.sendTaskRequest({
      type: 'schedule_task',
      taskId: 't1',
      prompt: 'do something',
      schedule_type: 'cron',
      schedule_value: '* * * * *',
    });
    expect(mockPublish).toHaveBeenCalledOnce();
    const [channel, payload] = mockPublish.mock.calls[0];
    expect(channel).toBe(`kubeclaw:tasks:${GROUP}`);
    const data = JSON.parse(payload);
    expect(data.type).toBe('schedule_task');
    expect(data.payload.taskId).toBe('t1');
  });

  it('sendOutput publishes to the messages channel with output payload', async () => {
    await client.connect();
    await client.sendOutput({ status: 'success', result: 'done' });
    expect(mockPublish).toHaveBeenCalledOnce();
    const [channel, payload] = mockPublish.mock.calls[0];
    expect(channel).toBe(`kubeclaw:messages:${GROUP}`);
    const data = JSON.parse(payload);
    expect(data.type).toBe('output');
    expect(data.payload.status).toBe('success');
  });

  it('sendLog publishes to the logs channel', async () => {
    await client.connect();
    await client.sendLog('info', 'test log');
    expect(mockPublish).toHaveBeenCalledOnce();
    const [channel, payload] = mockPublish.mock.calls[0];
    expect(channel).toBe(`kubeclaw:logs:${GROUP}`);
    const data = JSON.parse(payload);
    expect(data.type).toBe('log');
    expect(data.level).toBe('info');
  });

  it('listenForMessages yields text from the input stream', async () => {
    await client.connect();
    const streamKey = `kubeclaw:input:${JOB_ID}`;

    let callCount = 0;
    mockXRead.mockImplementation(async () => {
      callCount++;
      if (callCount === 1) {
        return [
          {
            name: streamKey,
            messages: [
              {
                id: '1-0',
                message: { text: 'first' },
              },
            ],
          },
        ];
      }
      return null;
    });

    const gen = client.listenForMessages();
    const result1 = await gen.next();
    expect(result1.value).toBe('first');
    expect(result1.done).toBe(false);

    await gen.return();
  });

  it('disconnect calls redis.disconnect', async () => {
    await client.connect();
    await client.disconnect();
    expect(mockDisconnect).toHaveBeenCalledOnce();
  });

  it('operations throw when not connected', async () => {
    await expect(client.sendMessage('hi')).rejects.toThrow('Redis not connected');
    await expect(client.sendOutput({ status: 'success', result: 'x' })).rejects.toThrow(
      'Redis not connected',
    );
  });
});
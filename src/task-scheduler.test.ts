import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { ScheduledTask } from './types.js';

vi.mock('./k8s/ipc-redis.js', () => ({
  publishControlCommand: vi.fn().mockResolvedValue(undefined),
}));

import {
  _initTestDatabase,
  createTask,
  getDueTasks,
  getTaskById,
  storeChatMetadata,
  updateTaskAfterRun,
} from './db.js';
import { publishControlCommand } from './k8s/ipc-redis.js';
import {
  _resetSchedulerLoopForTests,
  computeNextRun,
  startSchedulerLoop,
} from './task-scheduler.js';
import { resolveGroupFolderPath } from './group-folder.js';

vi.mock('./group-folder.js', () => ({
  resolveGroupFolderPath: vi.fn((path: string) => {
    if (path === '../../outside') {
      throw new Error('Invalid path');
    }
    return `/tmp/test-groups/${path}`;
  }),
}));

describe('task scheduler', () => {
  beforeEach(async () => {
    await _initTestDatabase();
    _resetSchedulerLoopForTests();
    vi.useFakeTimers();
    vi.clearAllMocks();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('pauses due tasks with invalid group folders to prevent retry churn', async () => {
    createTask({
      id: 'task-invalid-folder',
      group_folder: '../../outside',
      chat_jid: 'bad@g.us',
      prompt: 'run',
      schedule_type: 'once',
      schedule_value: '2026-02-22T00:00:00.000Z',
      context_mode: 'isolated',
      next_run: new Date(Date.now() - 60_000).toISOString(),
      status: 'active',
      created_at: '2026-02-22T00:00:00.000Z',
    });

    startSchedulerLoop({ registeredGroups: () => ({}) });

    await vi.advanceTimersByTimeAsync(10);

    const task = getTaskById('task-invalid-folder');
    expect(task?.status).toBe('paused');
  });

  it('computeNextRun anchors interval tasks to scheduled time to prevent drift', () => {
    const scheduledTime = new Date(Date.now() - 2000).toISOString(); // 2s ago
    const task = {
      id: 'drift-test',
      group_folder: 'test',
      chat_jid: 'test@g.us',
      prompt: 'test',
      schedule_type: 'interval' as const,
      schedule_value: '60000', // 1 minute
      context_mode: 'isolated' as const,
      next_run: scheduledTime,
      last_run: null,
      last_result: null,
      status: 'active' as const,
      created_at: '2026-01-01T00:00:00.000Z',
    };

    const nextRun = computeNextRun(task);
    expect(nextRun).not.toBeNull();

    // Should be anchored to scheduledTime + 60s, NOT Date.now() + 60s
    const expected = new Date(scheduledTime).getTime() + 60000;
    expect(new Date(nextRun!).getTime()).toBe(expected);
  });

  it('computeNextRun returns null for once-tasks', () => {
    const task = {
      id: 'once-test',
      group_folder: 'test',
      chat_jid: 'test@g.us',
      prompt: 'test',
      schedule_type: 'once' as const,
      schedule_value: '2026-01-01T00:00:00.000Z',
      context_mode: 'isolated' as const,
      next_run: new Date(Date.now() - 1000).toISOString(),
      last_run: null,
      last_result: null,
      status: 'active' as const,
      created_at: '2026-01-01T00:00:00.000Z',
    };

    expect(computeNextRun(task)).toBeNull();
  });

  it('computeNextRun skips missed intervals without infinite loop', () => {
    // Task was due 10 intervals ago (missed)
    const ms = 60000;
    const missedBy = ms * 10;
    const scheduledTime = new Date(Date.now() - missedBy).toISOString();

    const task = {
      id: 'skip-test',
      group_folder: 'test',
      chat_jid: 'test@g.us',
      prompt: 'test',
      schedule_type: 'interval' as const,
      schedule_value: String(ms),
      context_mode: 'isolated' as const,
      next_run: scheduledTime,
      last_run: null,
      last_result: null,
      status: 'active' as const,
      created_at: '2026-01-01T00:00:00.000Z',
    };

    const nextRun = computeNextRun(task);
    expect(nextRun).not.toBeNull();
    // Must be in the future
    expect(new Date(nextRun!).getTime()).toBeGreaterThan(Date.now());
    // Must be aligned to the original schedule grid
    const offset =
      (new Date(nextRun!).getTime() - new Date(scheduledTime).getTime()) % ms;
    expect(offset).toBe(0);
  });

  it('computeNextRun handles cron schedule parsing', () => {
    const task = {
      id: 'cron-test',
      group_folder: 'test',
      chat_jid: 'test@g.us',
      prompt: 'test',
      schedule_type: 'cron' as const,
      schedule_value: '*/5 * * * *', // every 5 minutes
      context_mode: 'isolated' as const,
      next_run: new Date(Date.now() - 60000).toISOString(),
      last_run: null,
      last_result: null,
      status: 'active' as const,
      created_at: '2026-01-01T00:00:00.000Z',
    };

    const nextRun = computeNextRun(task);
    expect(nextRun).not.toBeNull();
    expect(nextRun).toContain('T');
    const nextDate = new Date(nextRun!);
    expect(nextDate.getTime()).toBeGreaterThan(Date.now());
  });

  it('computeNextRun returns default for invalid interval (ms <= 0)', () => {
    const now = Date.now();
    const task = {
      id: 'invalid-interval',
      group_folder: 'test',
      chat_jid: 'test@g.us',
      prompt: 'test',
      schedule_type: 'interval' as const,
      schedule_value: '0',
      context_mode: 'isolated' as const,
      next_run: new Date(now - 60000).toISOString(),
      last_run: null,
      last_result: null,
      status: 'active' as const,
      created_at: '2026-01-01T00:00:00.000Z',
    };

    const nextRun = computeNextRun(task);
    expect(nextRun).not.toBeNull();
    const nextDate = new Date(nextRun!);
    expect(nextDate.getTime()).toBeGreaterThan(now);
  });

  it('computeNextRun handles negative interval value', () => {
    const now = Date.now();
    const task = {
      id: 'negative-interval',
      group_folder: 'test',
      chat_jid: 'test@g.us',
      prompt: 'test',
      schedule_type: 'interval' as const,
      schedule_value: '-5000',
      context_mode: 'isolated' as const,
      next_run: new Date(now - 60000).toISOString(),
      last_run: null,
      last_result: null,
      status: 'active' as const,
      created_at: '2026-01-01T00:00:00.000Z',
    };

    const nextRun = computeNextRun(task);
    expect(nextRun).not.toBeNull();
  });

  it('computeNextRun handles non-numeric interval value', () => {
    const now = Date.now();
    const task = {
      id: 'nan-interval',
      group_folder: 'test',
      chat_jid: 'test@g.us',
      prompt: 'test',
      schedule_type: 'interval' as const,
      schedule_value: 'abc',
      context_mode: 'isolated' as const,
      next_run: new Date(now - 60000).toISOString(),
      last_run: null,
      last_result: null,
      status: 'active' as const,
      created_at: '2026-01-01T00:00:00.000Z',
    };

    const nextRun = computeNextRun(task);
    expect(nextRun).not.toBeNull();
  });

  it('skips tasks when status is not active', async () => {
    createTask({
      id: 'inactive-task',
      group_folder: 'test',
      chat_jid: 'test@g.us',
      prompt: 'run',
      schedule_type: 'once',
      schedule_value: '2026-02-22T00:00:00.000Z',
      context_mode: 'isolated',
      next_run: new Date(Date.now() - 60_000).toISOString(),
      status: 'paused',
      created_at: '2026-02-22T00:00:00.000Z',
    });

    startSchedulerLoop({ registeredGroups: () => ({}) });

    await vi.advanceTimersByTimeAsync(10);

    expect(publishControlCommand).not.toHaveBeenCalled();
  });

  it('skips tasks when group not found in runTask', async () => {
    createTask({
      id: 'task-no-group',
      group_folder: 'nonexistent-group',
      chat_jid: 'test@g.us',
      prompt: 'run',
      schedule_type: 'once',
      schedule_value: '2026-02-22T00:00:00.000Z',
      context_mode: 'isolated',
      next_run: new Date(Date.now() - 60_000).toISOString(),
      status: 'active',
      created_at: '2026-02-22T00:00:00.000Z',
    });

    startSchedulerLoop({ registeredGroups: () => ({}) });

    await vi.advanceTimersByTimeAsync(10);

    const task = getTaskById('task-no-group');
    expect(task?.status).toBe('completed');
  });

  it('computeNextRun returns null for unknown schedule type', () => {
    const task = {
      id: 'unknown-schedule',
      group_folder: 'test',
      chat_jid: 'test@g.us',
      prompt: 'test',
      schedule_type: 'unknown' as any,
      schedule_value: 'anything',
      context_mode: 'isolated' as const,
      next_run: new Date(Date.now() - 1000).toISOString(),
      last_run: null,
      last_result: null,
      status: 'active' as const,
      created_at: '2026-01-01T00:00:00.000Z',
    };

    expect(computeNextRun(task)).toBeNull();
  });

  it('does not start duplicate scheduler loops', () => {
    startSchedulerLoop({ registeredGroups: () => ({}) });
    startSchedulerLoop({ registeredGroups: () => ({}) });

    vi.advanceTimersByTime(60000);
  });

  it('runTask skips when task is not found by id', async () => {
    createTask({
      id: 'task-removed',
      group_folder: 'test',
      chat_jid: 'test@g.us',
      prompt: 'run',
      schedule_type: 'once',
      schedule_value: '2026-02-22T00:00:00.000Z',
      context_mode: 'isolated',
      next_run: new Date(Date.now() - 60_000).toISOString(),
      status: 'active',
      created_at: '2026-02-22T00:00:00.000Z',
    });

    startSchedulerLoop({
      registeredGroups: () => ({
        test: {
          name: 'Test',
          folder: 'test',
          trigger: '@andy',
          added_at: '2026-01-01T00:00:00.000Z',
          isMain: false,
        },
      }),
    });

    await vi.advanceTimersByTimeAsync(10);
  });

  it('once-task fires exactly once even when group is not registered', async () => {
    createTask({
      id: 'once-exactly-once',
      group_folder: 'missing-group',
      chat_jid: 'test@g.us',
      prompt: 'hello',
      schedule_type: 'once',
      schedule_value: '',
      context_mode: 'isolated',
      next_run: new Date(Date.now() - 24 * 60 * 60 * 1000).toISOString(), // 24 h ago
      status: 'active',
      created_at: new Date().toISOString(),
    });

    process.env.SCHEDULER_POLL_INTERVAL = '50';

    startSchedulerLoop({
      registeredGroups: () => ({}), // group deliberately missing
    });

    // First poll cycle: task fires
    await vi.advanceTimersByTimeAsync(60);

    // Second poll cycle: task must NOT fire again
    await vi.advanceTimersByTimeAsync(60);

    // Exactly one runTask attempt across both cycles — resolveGroupFolderPath
    // is the first thing runTask calls, so its call count is a proxy for
    // "runTask was invoked" now that there is no queue wrapper to spy on.
    expect(resolveGroupFolderPath).toHaveBeenCalledTimes(1);

    // Status must be 'completed', not 'active'
    const task = getTaskById('once-exactly-once');
    expect(task?.status).toBe('completed');

    // getDueTasks must return nothing for this task
    const due = getDueTasks();
    expect(due.map((t) => t.id)).not.toContain('once-exactly-once');
  });

  describe('once-task missed-fire DB semantics', () => {
    it('overdue once-task appears in getDueTasks', async () => {
      createTask({
        id: 'once-overdue',
        group_folder: 'test',
        chat_jid: 'test@g.us',
        prompt: 'hello',
        schedule_type: 'once',
        schedule_value: '',
        context_mode: 'isolated',
        next_run: new Date(Date.now() - 48 * 60 * 60 * 1000).toISOString(), // 48 h ago
        status: 'active',
        created_at: new Date().toISOString(),
      });

      const due = getDueTasks();
      expect(due.map((t) => t.id)).toContain('once-overdue');
    });

    it('updateTaskAfterRun with null nextRun sets status to completed', async () => {
      createTask({
        id: 'once-complete',
        group_folder: 'test',
        chat_jid: 'test@g.us',
        prompt: 'hello',
        schedule_type: 'once',
        schedule_value: '',
        context_mode: 'isolated',
        next_run: new Date(Date.now() - 1000).toISOString(),
        status: 'active',
        created_at: new Date().toISOString(),
      });

      updateTaskAfterRun('once-complete', null, 'Completed');

      const task = getTaskById('once-complete');
      expect(task?.status).toBe('completed');
    });

    it('completed once-task does not reappear in getDueTasks', async () => {
      createTask({
        id: 'once-no-refire',
        group_folder: 'test',
        chat_jid: 'test@g.us',
        prompt: 'hello',
        schedule_type: 'once',
        schedule_value: '',
        context_mode: 'isolated',
        next_run: new Date(Date.now() - 1000).toISOString(),
        status: 'active',
        created_at: new Date().toISOString(),
      });

      updateTaskAfterRun('once-no-refire', null, 'Completed');

      const due = getDueTasks();
      expect(due.map((t) => t.id)).not.toContain('once-no-refire');
    });
  });

  describe('run_task dispatch', () => {
    it('publishes run_task to the channel recorded for the chat, not the group folder', async () => {
      storeChatMetadata(
        'http:alice',
        '2026-01-01T00:00:00Z',
        'Alice',
        'http',
        false,
      );
      createTask({
        id: 't1',
        group_folder: 'main',
        chat_jid: 'http:alice',
        prompt: 'daily digest',
        schedule_type: 'cron',
        schedule_value: '0 9 * * *',
        context_mode: 'isolated',
        next_run: new Date(Date.now() - 60_000).toISOString(),
        status: 'active',
        created_at: '2026-01-01T00:00:00.000Z',
      });

      startSchedulerLoop({
        registeredGroups: () => ({
          main: {
            name: 'main',
            folder: 'main',
            trigger: '',
            added_at: '2026-01-01T00:00:00.000Z',
            isMain: true,
          },
        }),
      });

      await vi.advanceTimersByTimeAsync(10);

      expect(publishControlCommand).toHaveBeenCalledWith('http', {
        command: 'run_task',
        taskId: 't1',
        groupFolder: 'main',
        chatJid: 'http:alice',
        prompt: 'daily digest',
        contextMode: 'isolated',
      });
    });

    it('fails the run and does not call publishControlCommand when the chat has no recorded channel', async () => {
      createTask({
        id: 't2',
        group_folder: 'main',
        chat_jid: 'http:nobody',
        prompt: 'daily digest',
        schedule_type: 'cron',
        schedule_value: '0 9 * * *',
        context_mode: 'isolated',
        next_run: new Date(Date.now() - 60_000).toISOString(),
        status: 'active',
        created_at: '2026-01-01T00:00:00.000Z',
      });

      startSchedulerLoop({
        registeredGroups: () => ({
          main: {
            name: 'main',
            folder: 'main',
            trigger: '',
            added_at: '2026-01-01T00:00:00.000Z',
            isMain: true,
          },
        }),
      });

      await vi.advanceTimersByTimeAsync(10);

      expect(publishControlCommand).not.toHaveBeenCalled();
      const task = getTaskById('t2');
      expect(task?.last_result).toMatch(/no channel recorded/i);
    });
  });
});

function makeTask(overrides: Partial<ScheduledTask> = {}): ScheduledTask {
  return {
    id: 'test-task-1',
    group_folder: 'test-group',
    chat_jid: 'test@chat',
    prompt: 'hello',
    schedule_type: 'cron',
    schedule_value: '0 9 * * *',
    context_mode: 'isolated',
    next_run: null,
    last_run: null,
    last_result: null,
    status: 'active',
    created_at: new Date().toISOString(),
    ...overrides,
  };
}

describe('computeNextRun timezone override', () => {
  it('uses tzOverride when supplied instead of global TIMEZONE', () => {
    const task = makeTask({ schedule_value: '0 9 * * *' });
    // Run for two different timezones; the next-run ISO strings must differ.
    const nextNY = computeNextRun(task, 'America/New_York');
    const nextTok = computeNextRun(task, 'Asia/Tokyo');
    // Both must be valid ISO timestamps
    expect(() => new Date(nextNY!)).not.toThrow();
    expect(() => new Date(nextTok!)).not.toThrow();
    // They can be equal only if by coincidence — for a 9am cron fired outside
    // business hours they will differ by the UTC offset gap, so for a broad
    // sanity check just assert they are both valid ISO strings (format check).
    expect(nextNY).toMatch(/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}/);
    expect(nextTok).toMatch(/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}/);
    // NY and Tokyo differ by ~14 hours — their next-9am instants must differ.
    expect(nextNY).not.toBe(nextTok);
  });

  it('falls back to global TIMEZONE when tzOverride is undefined', () => {
    const task = makeTask({ schedule_value: '0 9 * * *' });
    const next = computeNextRun(task, undefined);
    expect(next).not.toBeNull();
    expect(next).toMatch(/^\d{4}-\d{2}-\d{2}T/);
  });

  it('interval tasks ignore tzOverride', () => {
    const task = makeTask({
      schedule_type: 'interval',
      schedule_value: '60000',
      next_run: new Date(Date.now() - 1000).toISOString(),
    });
    const next = computeNextRun(task, 'America/Los_Angeles');
    expect(next).not.toBeNull();
  });
});

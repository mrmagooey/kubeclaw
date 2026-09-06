import { CronExpressionParser } from 'cron-parser';
import fs from 'fs';

import { SCHEDULER_POLL_INTERVAL, TIMEZONE } from './config.js';
import {
  getChatByJid,
  getDueTasks,
  getTaskById,
  logTaskRun,
  updateTask,
  updateTaskAfterRun,
} from './db.js';
import { publishControlCommand } from './k8s/ipc-redis.js';
import { resolveGroupFolderPath } from './group-folder.js';
import { logger } from './logger.js';
import { RegisteredGroup, ScheduledTask } from './types.js';

/**
 * Compute the next run time for a recurring task, anchored to the
 * task's scheduled time rather than Date.now() to prevent cumulative
 * drift on interval-based tasks.
 *
 * @param task - The task to compute for.
 * @param tzOverride - Optional IANA timezone that takes precedence over the
 *   global TIMEZONE constant (used when a group has a profile timezone set).
 *
 * Co-authored-by: @community-pr-601
 */
export function computeNextRun(
  task: ScheduledTask,
  tzOverride?: string,
): string | null {
  if (task.schedule_type === 'once') return null;

  const tz = tzOverride ?? TIMEZONE;
  const now = Date.now();

  if (task.schedule_type === 'cron') {
    const interval = CronExpressionParser.parse(task.schedule_value, { tz });
    return interval.next().toISOString();
  }

  if (task.schedule_type === 'interval') {
    const ms = parseInt(task.schedule_value, 10);
    if (!ms || ms <= 0) {
      // Guard against malformed interval that would cause an infinite loop
      logger.warn(
        { taskId: task.id, value: task.schedule_value },
        'Invalid interval value',
      );
      return new Date(now + 60_000).toISOString();
    }
    // Anchor to the scheduled time, not now, to prevent drift.
    // Skip past any missed intervals so we always land in the future.
    let next = new Date(task.next_run!).getTime() + ms;
    while (next <= now) {
      next += ms;
    }
    return new Date(next).toISOString();
  }

  return null;
}

export interface SchedulerDependencies {
  registeredGroups: () => Record<string, RegisteredGroup>;
}

async function runTask(
  task: ScheduledTask,
  deps: SchedulerDependencies,
): Promise<void> {
  const startTime = Date.now();
  let groupDir: string;
  try {
    groupDir = resolveGroupFolderPath(task.group_folder);
  } catch (err) {
    const error = err instanceof Error ? err.message : String(err);
    // Stop retry churn for malformed legacy rows.
    updateTask(task.id, { status: 'paused' });
    logger.error(
      { taskId: task.id, groupFolder: task.group_folder, error },
      'Task has invalid group folder',
    );
    logTaskRun({
      task_id: task.id,
      run_at: new Date().toISOString(),
      duration_ms: Date.now() - startTime,
      status: 'error',
      result: null,
      error,
    });
    return;
  }
  const groups = deps.registeredGroups();
  const group = Object.values(groups).find(
    (g) => g.folder === task.group_folder,
  );

  if (!group) {
    const errorMsg = `Group not found: ${task.group_folder}`;
    logger.error(
      { taskId: task.id, groupFolder: task.group_folder },
      'Group not found for task',
    );
    logTaskRun({
      task_id: task.id,
      run_at: new Date().toISOString(),
      duration_ms: Date.now() - startTime,
      status: 'error',
      result: null,
      error: errorMsg,
    });
    // Use updateTaskAfterRun so once-tasks are marked completed and recurring
    // tasks have their next_run advanced — preventing unbounded retry churn.
    const nextRun = computeNextRun(task);
    updateTaskAfterRun(task.id, nextRun, `Error: ${errorMsg}`);
    return;
  }

  fs.mkdirSync(groupDir, { recursive: true });

  const chat = getChatByJid(task.chat_jid);
  if (!chat?.channel) {
    logger.error(
      { taskId: task.id, chatJid: task.chat_jid },
      'Cannot dispatch scheduled task: no channel is recorded for this chat (no inbound message ever seen for it)',
    );
    logTaskRun({
      task_id: task.id,
      run_at: new Date().toISOString(),
      duration_ms: Date.now() - startTime,
      status: 'error',
      result: null,
      error: `No channel recorded for chat ${task.chat_jid}`,
    });
    updateTaskAfterRun(
      task.id,
      computeNextRun(task),
      'Error: no channel recorded for this chat',
    );
    return;
  }

  logger.info(
    { taskId: task.id, group: task.group_folder, channel: chat.channel },
    'Dispatching scheduled task to owning channel pod',
  );

  await publishControlCommand(chat.channel, {
    command: 'run_task',
    taskId: task.id,
    groupFolder: task.group_folder,
    chatJid: task.chat_jid,
    prompt: task.prompt,
    contextMode: task.context_mode,
  });

  // Run outcome (status, result, next_run) now arrives asynchronously via the
  // orchestrator's task-request watcher (src/k8s/ipc-redis.ts, case
  // 'task_run_report'), which calls logTaskRun/updateTaskAfterRun the same
  // way this function used to, inline, right here.
}

let schedulerRunning = false;

export function startSchedulerLoop(deps: SchedulerDependencies): void {
  if (schedulerRunning) {
    logger.debug('Scheduler loop already running, skipping duplicate start');
    return;
  }
  schedulerRunning = true;
  logger.info('Scheduler loop started');

  const loop = async () => {
    try {
      const dueTasks = getDueTasks();
      if (dueTasks.length > 0) {
        logger.info({ count: dueTasks.length }, 'Found due tasks');
      }

      for (const task of dueTasks) {
        // Re-check task status in case it was paused/cancelled
        const currentTask = getTaskById(task.id);
        if (!currentTask || currentTask.status !== 'active') {
          continue;
        }

        runTask(currentTask, deps).catch((err) =>
          logger.error(
            { err, taskId: currentTask.id },
            'runTask failed to publish run_task',
          ),
        );
      }
    } catch (err) {
      logger.error({ err }, 'Error in scheduler loop');
    }

    // Re-read interval each iteration to allow tests to override via env var
    const pollMs =
      parseInt(process.env.SCHEDULER_POLL_INTERVAL || '', 10) ||
      SCHEDULER_POLL_INTERVAL;
    setTimeout(loop, pollMs);
  };

  loop();
}

/** @internal - for tests only. */
export function _resetSchedulerLoopForTests(): void {
  schedulerRunning = false;
}

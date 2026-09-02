/**
 * KubeClaw Agent Runner
 * Uses pi-agent-core for the agentic loop. No hand-rolled tool dispatch.
 *
 * Input protocol:
 *   ContainerInput JSON piped to stdin (built by entrypoint.sh from env vars)
 *
 * Output protocol:
 *   Each result wrapped in OUTPUT_START_MARKER / OUTPUT_END_MARKER pairs on stdout
 *   In K8s mode: also published to Redis kubeclaw:messages:${groupFolder}
 *
 * Tool calls: catalog tools are routed BY NAME through the orchestrator's
 *   kubeclaw:spawn-tool-pod stream → sidecar tool pod → kubeclaw:toolresults
 *   (identical to the channel's DirectLLMRunner). IPC tools (send_message,
 *   schedule_task, …) publish to Redis directly, no tool pod.
 *
 * Superuser mode (KUBECLAW_SUPERUSER=true):
 *   Adds local_bash, local_read, local_write, local_edit tools that run directly
 *   in this process. Only set by the bootstrap Job (Mode 1); never on normal agent jobs.
 *
 * Follow-up messages: read from kubeclaw:input:{jobId} Redis stream.
 *   No filesystem IPC polling.
 */

import fs from 'fs';
import path from 'path';
import { pathToFileURL } from 'url';
import { execFile } from 'child_process';
import { promisify } from 'util';
import { randomUUID } from 'crypto';
import { Agent } from '@mariozechner/pi-agent-core';
import type {
  AgentTool,
  AgentEvent,
  AgentMessage,
} from '@mariozechner/pi-agent-core';
import { Type, streamSimple } from '@mariozechner/pi-ai';
import type { Api, TSchema } from '@mariozechner/pi-ai';
import { createClient, RedisClientType } from 'redis';
import { CronExpressionParser } from 'cron-parser';
import { RedisIPCClient } from './redis/ipc-client.js';
import { buildModel, getApiKeyForProvider } from './model.js';
import type { CatalogTool } from './tool-catalog.js';
import { loadCatalog } from './tool-catalog.js';
import { installProxyDispatcher } from './proxy-dispatcher.js';

const execFileAsync = promisify(execFile);

// ---- Input / Output protocol ----

interface ContainerInput {
  prompt: string;
  sessionId?: string;
  groupFolder: string;
  chatJid: string;
  isMain: boolean;
  isScheduledTask?: boolean;
  assistantName?: string;
  secrets?: Record<string, string>;
}

interface ContainerOutput {
  status: 'success' | 'error';
  result: string | null;
  newSessionId?: string;
  error?: string;
}

const OUTPUT_START_MARKER = '---KUBECLAW_OUTPUT_START---';
const OUTPUT_END_MARKER = '---KUBECLAW_OUTPUT_END---';

let redisIpcClient: RedisIPCClient | null = null;

function writeOutput(output: ContainerOutput): void {
  console.log(OUTPUT_START_MARKER);
  console.log(JSON.stringify(output));
  console.log(OUTPUT_END_MARKER);
  if (redisIpcClient) {
    redisIpcClient.sendOutput(output).catch((err) => {
      log(
        `Warning: failed to publish output to Redis: ${err instanceof Error ? err.message : String(err)}`,
      );
    });
  }
}

function log(msg: string): void {
  console.error(`[agent-runner] ${msg}`);
}

// ---- Stdin ----

async function readStdin(): Promise<string> {
  return new Promise((resolve, reject) => {
    let data = '';
    process.stdin.setEncoding('utf8');
    process.stdin.on('data', (chunk) => {
      data += chunk;
    });
    process.stdin.on('end', () => resolve(data));
    process.stdin.on('error', reject);
  });
}

// ---- Conversation history ----

const HISTORY_FILE = '/workspace/group/.conversation.json';
const MAX_HISTORY_MESSAGES = parseInt(
  process.env.KUBECLAW_HISTORY_MAX || '100',
  10,
);

interface ConversationHistory {
  messages: AgentMessage[];
  updatedAt: string;
}

/**
 * Load conversation history, migrating from OpenAI format if needed.
 * OpenAI format uses role: 'user'|'assistant'|'system'|'tool' with string content.
 * AgentMessage uses role: 'user'|'assistant'|'toolResult' with structured content.
 */
function loadHistory(): AgentMessage[] {
  try {
    if (!fs.existsSync(HISTORY_FILE)) return [];
    const raw = JSON.parse(fs.readFileSync(HISTORY_FILE, 'utf-8'));
    const messages: unknown[] = raw.messages ?? [];
    if (messages.length === 0) return [];

    // Detect OpenAI format: first non-system message has string content or role 'tool'
    const first = messages.find((m: any) => m.role !== 'system') as any;
    if (first && (typeof first.content === 'string' || first.role === 'tool')) {
      return migrateOpenAIHistory(messages as OpenAIMessage[]);
    }

    return messages as AgentMessage[];
  } catch {
    return [];
  }
}

interface OpenAIMessage {
  role: string;
  content: string | null;
  tool_calls?: Array<{
    id: string;
    type: string;
    function: { name: string; arguments: string };
  }>;
  tool_call_id?: string;
}

function migrateOpenAIHistory(messages: OpenAIMessage[]): AgentMessage[] {
  const result: AgentMessage[] = [];
  const now = Date.now();

  for (const msg of messages) {
    if (msg.role === 'system') continue; // system prompts are not stored in AgentMessage history

    if (msg.role === 'user') {
      result.push({
        role: 'user',
        content:
          typeof msg.content === 'string'
            ? [{ type: 'text', text: msg.content }]
            : msg.content || '',
        timestamp: now,
      });
    } else if (msg.role === 'assistant') {
      const content: Array<
        | { type: 'text'; text: string }
        | {
            type: 'toolCall';
            id: string;
            name: string;
            arguments: Record<string, any>;
          }
      > = [];
      if (msg.content) {
        content.push({ type: 'text', text: msg.content });
      }
      if (msg.tool_calls) {
        for (const tc of msg.tool_calls) {
          let args: Record<string, any> = {};
          try {
            args = JSON.parse(tc.function.arguments);
          } catch {
            /* empty */
          }
          content.push({
            type: 'toolCall',
            id: tc.id,
            name: tc.function.name,
            arguments: args,
          });
        }
      }
      result.push({
        role: 'assistant',
        content,
        api: 'openai-completions' as Api,
        provider: 'openai',
        model: 'unknown',
        usage: {
          input: 0,
          output: 0,
          cacheRead: 0,
          cacheWrite: 0,
          totalTokens: 0,
          cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
        },
        stopReason: msg.tool_calls?.length ? 'toolUse' : 'stop',
        timestamp: now,
      });
    } else if (msg.role === 'tool') {
      result.push({
        role: 'toolResult',
        toolCallId: msg.tool_call_id || '',
        toolName: 'unknown',
        content: [{ type: 'text', text: msg.content || '' }],
        isError: false,
        timestamp: now,
      });
    }
  }
  return result;
}

function saveHistory(messages: AgentMessage[]): void {
  try {
    // Filter out system-level or non-standard messages, keep user/assistant/toolResult
    const saveable = messages.filter(
      (m) =>
        m.role === 'user' || m.role === 'assistant' || m.role === 'toolResult',
    );
    const capped = saveable.slice(-MAX_HISTORY_MESSAGES);
    const data: ConversationHistory = {
      messages: capped,
      updatedAt: new Date().toISOString(),
    };
    fs.writeFileSync(HISTORY_FILE, JSON.stringify(data, null, 2));
  } catch (err) {
    log(
      `Warning: failed to save history: ${err instanceof Error ? err.message : String(err)}`,
    );
  }
}

// ---- System prompt ----

function loadSystemPrompt(assistantName?: string): string {
  const parts: string[] = [];

  // Per-group instructions
  try {
    const groupMd = fs
      .readFileSync('/workspace/group/CLAUDE.md', 'utf-8')
      .trim();
    if (groupMd) parts.push(groupMd);
  } catch {
    /* not present */
  }

  // Global instructions
  try {
    if (!parts.length) {
      const globalMd = fs
        .readFileSync('/workspace/global/CLAUDE.md', 'utf-8')
        .trim();
      if (globalMd) parts.push(globalMd);
    }
  } catch {
    /* not present */
  }

  if (parts.length === 0) {
    const name = assistantName || 'the assistant';
    return `You are ${name}, a helpful assistant. Be concise and direct.`;
  }

  return parts.join('\n\n');
}

// ---- Input stream manager ----

export interface InputEntry {
  type: string;
  text?: string;
}

export class InputStreamManager {
  private lastId = '0-0';
  private queue: InputEntry[] = [];
  private redis: RedisClientType;
  private streamKey: string;

  constructor(redis: RedisClientType, jobId: string) {
    this.redis = redis;
    this.streamKey = `kubeclaw:input:${jobId}`;
  }

  async poll(): Promise<void> {
    try {
      const response = await (this.redis as any).xRead(
        [{ key: this.streamKey, id: this.lastId }],
        { COUNT: 100 },
      );
      this._enqueue(response);
    } catch {
      /* ignore */
    }
  }

  async blockPoll(timeoutMs: number): Promise<void> {
    try {
      const response = await (this.redis as any).xRead(
        [{ key: this.streamKey, id: this.lastId }],
        { BLOCK: Math.max(100, timeoutMs), COUNT: 100 },
      );
      this._enqueue(response);
    } catch {
      /* ignore */
    }
  }

  drainUserMessages(): string[] {
    const msgs: string[] = [];
    const remaining: InputEntry[] = [];
    for (const entry of this.queue) {
      if (entry.type === 'message' && entry.text) msgs.push(entry.text);
      else remaining.push(entry);
    }
    this.queue = remaining;
    return msgs;
  }

  hasCloseSignal(): boolean {
    return this.queue.some((e) => e.type === 'close');
  }

  /** 'eoi' is emitted by the one-shot onProcess callback in src/k8s/ipc-redis.ts. */
  hasEndOfInput(): boolean {
    return this.queue.some((e) => e.type === 'eoi');
  }

  /** Public for unit testing only — not for production callers. */
  _enqueue(response: any): void {
    if (!response?.length) return;
    for (const stream of response) {
      for (const msg of (stream as any).messages ?? []) {
        this.lastId = msg.id;
        const f = msg.message as Record<string, string>;
        this.queue.push({
          type: f.type || '',
          text: f.text,
        });
      }
    }
  }
}

const SPAWN_TOOL_POD_STREAM = 'kubeclaw:spawn-tool-pod';
const CATALOG_TOOL_TIMEOUT_MS = 120_000;

/**
 * Execute a catalog tool by NAME via the orchestrator's spawn-tool-pod stream —
 * the same path the channel's DirectLLMRunner uses. Writes the call first, then
 * requests the sidecar pod (once per tool name), then block-reads the result
 * stream from '0-0' and correlates by requestId.
 */
export async function callCatalogToolViaRedis(
  redis: RedisClientType,
  agentJobId: string,
  groupFolder: string,
  channel: string,
  spec: CatalogTool,
  args: Record<string, unknown>,
  spawnedTools: Set<string>,
): Promise<string> {
  const toolName = spec.name;
  const timeoutMs = spec.timeout ?? CATALOG_TOOL_TIMEOUT_MS;
  const requestId = randomUUID();
  const callsStream = `kubeclaw:toolcalls:${agentJobId}:${toolName}`;
  const resultsStream = `kubeclaw:toolresults:${agentJobId}:${toolName}`;

  // Write the call BEFORE spawning so the pod (which reads from lastId='0-0')
  // cannot miss it.
  await (redis as any).xAdd(callsStream, '*', {
    requestId,
    tool: toolName,
    input: JSON.stringify(args),
  });

  if (!spawnedTools.has(toolName)) {
    spawnedTools.add(toolName);
    await (redis as any).xAdd(SPAWN_TOOL_POD_STREAM, '*', {
      agentJobId,
      groupFolder,
      category: toolName,
      timeout: String(timeoutMs),
      channel,
    });
    log(`Requested sidecar tool pod for ${toolName}`);
  }

  const deadline = Date.now() + timeoutMs;
  let lastId = '0-0';
  while (Date.now() < deadline) {
    const blockMs = Math.min(deadline - Date.now(), 5000);
    const response = await (redis as any).xRead(
      [{ key: resultsStream, id: lastId }],
      { BLOCK: blockMs, COUNT: 10 },
    );
    if (!response?.length) continue;
    for (const stream of response) {
      for (const msg of (stream as any).messages ?? []) {
        lastId = msg.id;
        const f = msg.message as Record<string, string>;
        if (f.requestId !== requestId) continue;
        if (f.error) return `Tool error: ${f.error}`;
        try {
          const parsed = JSON.parse(f.result ?? 'null');
          return typeof parsed === 'string'
            ? parsed
            : JSON.stringify(parsed, null, 2);
        } catch {
          return f.result ?? '';
        }
      }
    }
  }
  return `Tool timed out after ${Math.floor(timeoutMs / 1000)}s`;
}

// ---- IPC tool handlers ----

async function handleSendMessage(
  redis: RedisClientType,
  groupFolder: string,
  chatJid: string,
  args: Record<string, unknown>,
): Promise<string> {
  const text = String(args.text ?? '');
  const sender = args.sender ? String(args.sender) : undefined;
  await (redis as any).publish(
    `kubeclaw:messages:${groupFolder}`,
    JSON.stringify({
      type: 'message',
      chatJid,
      text,
      sender,
      groupFolder,
      timestamp: new Date().toISOString(),
    }),
  );
  return 'Message sent.';
}

async function handleScheduleTask(
  redis: RedisClientType,
  groupFolder: string,
  chatJid: string,
  isMain: boolean,
  args: Record<string, unknown>,
): Promise<string> {
  const scheduleType = String(args.schedule_type ?? 'once') as
    | 'cron'
    | 'interval'
    | 'once';
  const scheduleValue = String(args.schedule_value ?? '');

  if (scheduleType === 'cron') {
    try {
      CronExpressionParser.parse(scheduleValue);
    } catch {
      return `Invalid cron: "${scheduleValue}". Use format like "0 9 * * *".`;
    }
  } else if (scheduleType === 'interval') {
    const ms = parseInt(scheduleValue, 10);
    if (isNaN(ms) || ms <= 0)
      return `Invalid interval: "${scheduleValue}". Must be positive milliseconds.`;
  } else if (scheduleType === 'once') {
    if (/[Zz]$/.test(scheduleValue) || /[+-]\d{2}:\d{2}$/.test(scheduleValue)) {
      return `Timestamp must be local time without timezone suffix. Got "${scheduleValue}".`;
    }
    if (isNaN(new Date(scheduleValue).getTime())) {
      return `Invalid timestamp: "${scheduleValue}". Use local time like "2026-02-01T15:30:00".`;
    }
  }

  const targetJid =
    isMain && args.target_group_jid ? String(args.target_group_jid) : chatJid;
  const taskId = `task-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;

  await (redis as any).publish(
    `kubeclaw:tasks:${groupFolder}`,
    JSON.stringify({
      type: 'schedule_task',
      taskId,
      prompt: String(args.prompt ?? ''),
      schedule_type: scheduleType,
      schedule_value: scheduleValue,
      context_mode: String(args.context_mode ?? 'group'),
      targetJid,
      groupFolder,
      isMain,
    }),
  );
  return `Task ${taskId} scheduled: ${scheduleType} - ${scheduleValue}`;
}

function handleListTasks(groupFolder: string, isMain: boolean): string {
  const tasksFile = '/workspace/ipc/current_tasks.json';
  try {
    if (!fs.existsSync(tasksFile)) return 'No scheduled tasks found.';
    const all: any[] = JSON.parse(fs.readFileSync(tasksFile, 'utf-8'));
    const tasks = isMain
      ? all
      : all.filter((t) => t.groupFolder === groupFolder);
    if (tasks.length === 0) return 'No scheduled tasks found.';
    return (
      'Scheduled tasks:\n' +
      tasks
        .map(
          (t) =>
            `- [${t.id}] ${String(t.prompt).slice(0, 50)}... (${t.schedule_type}: ${t.schedule_value}) - ${t.status}, next: ${t.next_run || 'N/A'}`,
        )
        .join('\n')
    );
  } catch (err) {
    return `Error reading tasks: ${err instanceof Error ? err.message : String(err)}`;
  }
}

async function handleTaskLifecycle(
  redis: RedisClientType,
  groupFolder: string,
  isMain: boolean,
  type: string,
  args: Record<string, unknown>,
): Promise<string> {
  await (redis as any).publish(
    `kubeclaw:tasks:${groupFolder}`,
    JSON.stringify({
      type,
      taskId: String(args.task_id ?? ''),
      groupFolder,
      isMain,
    }),
  );
  return `Task ${args.task_id} ${type.replace('_task', '')} requested.`;
}

async function handleUpdateTask(
  redis: RedisClientType,
  groupFolder: string,
  isMain: boolean,
  args: Record<string, unknown>,
): Promise<string> {
  const payload: Record<string, unknown> = {
    type: 'update_task',
    taskId: String(args.task_id ?? ''),
    groupFolder,
    isMain,
  };
  if (args.prompt !== undefined) payload.prompt = args.prompt;
  if (args.schedule_type !== undefined)
    payload.schedule_type = args.schedule_type;
  if (args.schedule_value !== undefined)
    payload.schedule_value = args.schedule_value;

  await (redis as any).publish(
    `kubeclaw:tasks:${groupFolder}`,
    JSON.stringify(payload),
  );
  return `Task ${args.task_id} update requested.`;
}

async function handleRegisterGroup(
  redis: RedisClientType,
  groupFolder: string,
  isMain: boolean,
  args: Record<string, unknown>,
): Promise<string> {
  if (!isMain) return 'Only the main group can register new groups.';
  await (redis as any).publish(
    `kubeclaw:tasks:${groupFolder}`,
    JSON.stringify({
      type: 'register_group',
      jid: String(args.jid ?? ''),
      name: String(args.name ?? ''),
      folder: String(args.folder ?? ''),
      trigger: String(args.trigger ?? ''),
      groupFolder,
      isMain,
    }),
  );
  return `Group "${args.name}" registered.`;
}

// ---- Superuser local tools ----

async function localBash(args: Record<string, unknown>): Promise<string> {
  const command = String(args.command ?? '');
  const timeout = typeof args.timeout === 'number' ? args.timeout : 30_000;
  try {
    const { stdout, stderr } = await execFileAsync('bash', ['-c', command], {
      timeout,
      maxBuffer: 10 * 1024 * 1024,
    });
    return (stdout + (stderr ? `\nSTDERR:\n${stderr}` : '')).trim();
  } catch (err: any) {
    return `Error: ${err.message}\n${err.stdout ?? ''}\n${err.stderr ?? ''}`.trim();
  }
}

function localRead(args: Record<string, unknown>): string {
  const filePath = String(args.file_path ?? '');
  const offset = typeof args.offset === 'number' ? args.offset : 0;
  const limit = typeof args.limit === 'number' ? args.limit : undefined;
  try {
    const lines = fs.readFileSync(filePath, 'utf-8').split('\n');
    const slice =
      limit !== undefined
        ? lines.slice(offset, offset + limit)
        : lines.slice(offset);
    return slice.map((l, i) => `${offset + i + 1}\t${l}`).join('\n');
  } catch (err) {
    return `Error: ${err instanceof Error ? err.message : String(err)}`;
  }
}

function localWrite(args: Record<string, unknown>): string {
  const filePath = String(args.file_path ?? '');
  const content = String(args.content ?? '');
  try {
    fs.mkdirSync(path.dirname(filePath), { recursive: true });
    fs.writeFileSync(filePath, content);
    return `Written ${content.length} bytes to ${filePath}`;
  } catch (err) {
    return `Error: ${err instanceof Error ? err.message : String(err)}`;
  }
}

function localEdit(args: Record<string, unknown>): string {
  const filePath = String(args.file_path ?? '');
  const oldStr = String(args.old_string ?? '');
  const newStr = String(args.new_string ?? '');
  const replaceAll = args.replace_all === true;
  try {
    let content = fs.readFileSync(filePath, 'utf-8');
    if (!content.includes(oldStr)) return `old_string not found in ${filePath}`;
    content = replaceAll
      ? content.split(oldStr).join(newStr)
      : content.replace(oldStr, newStr);
    fs.writeFileSync(filePath, content);
    return `Edited ${filePath}`;
  } catch (err) {
    return `Error: ${err instanceof Error ? err.message : String(err)}`;
  }
}

// ---- AgentTool helpers ----

/** Create an AgentToolResult from a string. */
function textResult(text: string) {
  return {
    content: [{ type: 'text' as const, text }],
    details: undefined,
  };
}

// ---- Tool definitions (pi-agent-core AgentTool format) ----

interface BuildToolDefinitionsArgs {
  isSuperuser: boolean;
  isMain: boolean;
  redis: RedisClientType;
  agentJobId: string;
  groupFolder: string;
  chatJid: string;
  channel: string;
  catalogTools: CatalogTool[];
  spawnedTools: Set<string>;
}

export function buildToolDefinitions(
  args: BuildToolDefinitionsArgs,
): AgentTool<any>[] {
  const {
    isSuperuser,
    isMain,
    redis,
    agentJobId,
    groupFolder,
    chatJid,
    channel,
    catalogTools,
    spawnedTools,
  } = args;

  // Catalog tools — routed by name through the spawn-tool-pod stream, identical
  // to the channel's DirectLLMRunner. Parameters are plain JSON Schema (pi-ai
  // validates with AJV), so the catalog spec passes straight through.
  const tools: AgentTool<any>[] = catalogTools.map((spec) => ({
    name: spec.name,
    label: spec.name,
    description: spec.description,
    parameters: spec.parameters as unknown as TSchema,
    execute: async (_id: string, params: unknown) =>
      textResult(
        await callCatalogToolViaRedis(
          redis,
          agentJobId,
          groupFolder,
          channel,
          spec,
          params as Record<string, unknown>,
          spawnedTools,
        ),
      ),
  }));

  // IPC tools (in-process / Redis pub-sub) — unchanged.
  tools.push(
    {
      name: 'send_message',
      label: 'Send Message',
      description:
        'Send a message to the user immediately while still running. Use for progress updates.',
      parameters: Type.Object({
        text: Type.String(),
        sender: Type.Optional(
          Type.String({ description: 'Role/identity name (optional)' }),
        ),
      }),
      execute: async (_id, params) =>
        textResult(
          await handleSendMessage(
            redis,
            groupFolder,
            chatJid,
            params as Record<string, unknown>,
          ),
        ),
    },
    {
      name: 'schedule_task',
      label: 'Schedule Task',
      description: 'Schedule a recurring or one-time task.',
      parameters: Type.Object({
        prompt: Type.String(),
        schedule_type: Type.Union([
          Type.Literal('cron'),
          Type.Literal('interval'),
          Type.Literal('once'),
        ]),
        schedule_value: Type.String(),
        context_mode: Type.Optional(
          Type.Union([Type.Literal('group'), Type.Literal('isolated')]),
        ),
        target_group_jid: Type.Optional(Type.String()),
      }),
      execute: async (_id, params) =>
        textResult(
          await handleScheduleTask(
            redis,
            groupFolder,
            chatJid,
            isMain,
            params as Record<string, unknown>,
          ),
        ),
    },
    {
      name: 'list_tasks',
      label: 'List Tasks',
      description: 'List scheduled tasks.',
      parameters: Type.Object({}),
      execute: async () => textResult(handleListTasks(groupFolder, isMain)),
    },
    {
      name: 'pause_task',
      label: 'Pause Task',
      description: 'Pause a scheduled task.',
      parameters: Type.Object({
        task_id: Type.String(),
      }),
      execute: async (_id, params) =>
        textResult(
          await handleTaskLifecycle(
            redis,
            groupFolder,
            isMain,
            'pause_task',
            params as Record<string, unknown>,
          ),
        ),
    },
    {
      name: 'resume_task',
      label: 'Resume Task',
      description: 'Resume a paused task.',
      parameters: Type.Object({
        task_id: Type.String(),
      }),
      execute: async (_id, params) =>
        textResult(
          await handleTaskLifecycle(
            redis,
            groupFolder,
            isMain,
            'resume_task',
            params as Record<string, unknown>,
          ),
        ),
    },
    {
      name: 'cancel_task',
      label: 'Cancel Task',
      description: 'Cancel and delete a scheduled task.',
      parameters: Type.Object({
        task_id: Type.String(),
      }),
      execute: async (_id, params) =>
        textResult(
          await handleTaskLifecycle(
            redis,
            groupFolder,
            isMain,
            'cancel_task',
            params as Record<string, unknown>,
          ),
        ),
    },
    {
      name: 'update_task',
      label: 'Update Task',
      description: 'Update an existing scheduled task.',
      parameters: Type.Object({
        task_id: Type.String(),
        prompt: Type.Optional(Type.String()),
        schedule_type: Type.Optional(
          Type.Union([
            Type.Literal('cron'),
            Type.Literal('interval'),
            Type.Literal('once'),
          ]),
        ),
        schedule_value: Type.Optional(Type.String()),
      }),
      execute: async (_id, params) =>
        textResult(
          await handleUpdateTask(
            redis,
            groupFolder,
            isMain,
            params as Record<string, unknown>,
          ),
        ),
    },
  );

  if (isMain) {
    tools.push({
      name: 'register_group',
      label: 'Register Group',
      description: 'Register a new chat/group. Main group only.',
      parameters: Type.Object({
        jid: Type.String(),
        name: Type.String(),
        folder: Type.String(),
        trigger: Type.String(),
      }),
      execute: async (_id, params) =>
        textResult(
          await handleRegisterGroup(
            redis,
            groupFolder,
            isMain,
            params as Record<string, unknown>,
          ),
        ),
    });
    tools.push({
      name: 'deploy_channel',
      label: 'Deploy Channel',
      description:
        'Ask the orchestrator to create Kubernetes resources for a new channel pod. Pass the full multi-document YAML. Main group only.',
      parameters: Type.Object({
        yamlContent: Type.String({
          description:
            'Multi-document Kubernetes YAML to apply (Deployment, PVC, Service)',
        }),
      }),
      execute: async (_id, params) => {
        if (!isMain)
          return textResult(
            'deploy_channel is only available to the main group.',
          );
        await (redis as any).publish(
          `kubeclaw:tasks:${groupFolder}`,
          JSON.stringify({
            type: 'deploy_channel',
            yaml: String((params as any).yamlContent || ''),
            groupFolder,
          }),
        );
        return textResult('Deployment request sent to orchestrator.');
      },
    });
    tools.push({
      name: 'control_channel',
      label: 'Control Channel',
      description:
        'Send a control command to a running channel pod (e.g. reload to force reconnect). Main group only.',
      parameters: Type.Object({
        channelName: Type.String({
          description:
            'Channel pod name to control (e.g. telegram, irc, discord)',
        }),
        command: Type.Union([Type.Literal('reload')], {
          description: 'reload: disconnect and reconnect the channel',
        }),
      }),
      execute: async (_id, params) => {
        if (!isMain)
          return textResult(
            'control_channel is only available to the main group.',
          );
        await (redis as any).publish(
          `kubeclaw:tasks:${groupFolder}`,
          JSON.stringify({
            type: 'control_channel',
            channelName: String((params as any).channelName || ''),
            command: String((params as any).command || ''),
            groupFolder,
          }),
        );
        return textResult(
          `Control command '${(params as any).command}' sent to channel '${(params as any).channelName}'.`,
        );
      },
    });
  }

  if (isSuperuser) {
    tools.push(
      {
        name: 'local_bash',
        label: 'Local Bash',
        description:
          'Run a bash command directly in this container (superuser mode). Use to install packages, modify agent code, or perform system-level setup.',
        parameters: Type.Object({
          command: Type.String(),
          timeout: Type.Optional(Type.Number()),
        }),
        execute: async (_id, params) =>
          textResult(await localBash(params as Record<string, unknown>)),
      },
      {
        name: 'local_read',
        label: 'Local Read',
        description:
          "Read a file from this container's filesystem (superuser mode).",
        parameters: Type.Object({
          file_path: Type.String(),
          offset: Type.Optional(Type.Number()),
          limit: Type.Optional(Type.Number()),
        }),
        execute: async (_id, params) =>
          textResult(localRead(params as Record<string, unknown>)),
      },
      {
        name: 'local_write',
        label: 'Local Write',
        description: 'Write a file in this container (superuser mode).',
        parameters: Type.Object({
          file_path: Type.String(),
          content: Type.String(),
        }),
        execute: async (_id, params) =>
          textResult(localWrite(params as Record<string, unknown>)),
      },
      {
        name: 'local_edit',
        label: 'Local Edit',
        description: 'Edit a file in this container (superuser mode).',
        parameters: Type.Object({
          file_path: Type.String(),
          old_string: Type.String(),
          new_string: Type.String(),
          replace_all: Type.Optional(Type.Boolean()),
        }),
        execute: async (_id, params) =>
          textResult(localEdit(params as Record<string, unknown>)),
      },
    );
  }

  return tools;
}

// ---- Agentic loop ----

// Overridable because a legitimately longer bootstrap skill (e.g. telegram:
// npm ci, write channel-entry.js, validate it, ask for a token, validate the
// token, hash, commit) can need more rounds than a simple one. 20 remains the
// default for every non-bootstrap path.
const MAX_TOOL_ROUNDS =
  Number(process.env.KUBECLAW_MAX_TOOL_ROUNDS) > 0
    ? Number(process.env.KUBECLAW_MAX_TOOL_ROUNDS)
    : 20;

async function runAgentLoop(
  input: ContainerInput,
  redis: RedisClientType,
  inputStream: InputStreamManager,
  jobId: string,
): Promise<void> {
  const isSuperuser = process.env.KUBECLAW_SUPERUSER === 'true';
  const channel = process.env.KUBECLAW_CHANNEL ?? '';
  const spawnedTools = new Set<string>();
  const catalog = loadCatalog('/etc/kubeclaw/tools/tools.json');
  const catalogTools = catalog.getForChannel(channel);

  const systemPrompt = loadSystemPrompt(input.assistantName);
  const history = loadHistory();

  let prompt = input.prompt;
  if (input.isScheduledTask) {
    prompt = `[SCHEDULED TASK - sent automatically, not directly from a user]\n\n${prompt}`;
  }

  // Drain any pending IPC messages into initial prompt
  await inputStream.poll();
  const pending = inputStream.drainUserMessages();
  if (pending.length > 0) {
    prompt += '\n' + pending.join('\n');
  }

  const model = buildModel();
  const tools = buildToolDefinitions({
    isSuperuser,
    isMain: input.isMain,
    redis,
    agentJobId: jobId,
    groupFolder: input.groupFolder,
    chatJid: input.chatJid,
    channel,
    catalogTools,
    spawnedTools,
  });

  const sessionId = input.sessionId || randomUUID();
  let toolRounds = 0;

  const agent = new Agent({
    initialState: {
      systemPrompt,
      model,
      tools,
      messages: history,
    },
    getApiKey: getApiKeyForProvider,
    streamFn: streamSimple,
    // Steering: inject follow-up messages from Redis input stream mid-turn
    steeringMode: 'all',
    followUpMode: 'all',
  });

  // Track tool rounds and final response via event subscription
  let finalResponse = '';
  let agentError: string | undefined;

  agent.subscribe(async (event: AgentEvent) => {
    switch (event.type) {
      case 'turn_end':
        toolRounds++;
        if (toolRounds >= MAX_TOOL_ROUNDS) {
          log(`Max tool rounds (${MAX_TOOL_ROUNDS}) reached, aborting`);
          agent.abort();
        }

        // Check input stream for follow-up messages or close signal after each turn
        await inputStream.poll();
        if (inputStream.hasCloseSignal()) {
          log('Close signal received mid-loop');
          agent.abort();
          return;
        }
        {
          const followUps = inputStream.drainUserMessages();
          if (followUps.length > 0) {
            log(`Received ${followUps.length} follow-up message(s) mid-loop`);
            agent.steer({
              role: 'user',
              content: [{ type: 'text', text: followUps.join('\n') }],
              timestamp: Date.now(),
            });
          }
        }
        break;

      case 'agent_end': {
        // Extract final text from the last assistant message
        const endMessages = event.messages;
        const lastAssistant = [...endMessages]
          .reverse()
          .find(
            (m): m is Extract<AgentMessage, { role: 'assistant' }> =>
              (m as any).role === 'assistant',
          );
        if (lastAssistant) {
          const textParts = (lastAssistant as any).content
            .filter((c: any) => c.type === 'text')
            .map((c: any) => c.text);
          finalResponse = textParts.join('');
          if ((lastAssistant as any).errorMessage) {
            agentError = (lastAssistant as any).errorMessage;
          }
        }
        break;
      }
    }
  });

  try {
    await agent.prompt(prompt);

    if (agentError) {
      writeOutput({
        status: 'error',
        result: null,
        newSessionId: sessionId,
        error: agentError,
      });
    } else {
      writeOutput({
        status: 'success',
        result: finalResponse,
        newSessionId: sessionId,
      });
    }

    // Save conversation history (agent state has the full transcript)
    saveHistory(agent.state.messages);
  } catch (err) {
    const errorMsg = err instanceof Error ? err.message : String(err);
    log(`Agent error: ${errorMsg}`);
    writeOutput({
      status: 'error',
      result: null,
      newSessionId: sessionId,
      error: errorMsg,
    });
  }

  // Wait for follow-up messages or close/eoi signal
  log('Waiting for follow-up messages...');
  while (true) {
    await inputStream.blockPoll(5000);

    if (inputStream.hasCloseSignal()) {
      log('Close signal received, exiting');
      break;
    }

    if (inputStream.hasEndOfInput()) {
      log('End-of-input signal received, exiting');
      break;
    }

    const followUps = inputStream.drainUserMessages();
    if (followUps.length === 0) continue;

    log(`Processing ${followUps.length} follow-up message(s)`);
    const followUpPrompt = followUps.join('\n');

    // Reset tracking for the new prompt
    toolRounds = 0;
    finalResponse = '';
    agentError = undefined;

    try {
      await agent.prompt(followUpPrompt);

      if (agentError) {
        writeOutput({ status: 'error', result: null, error: agentError });
      } else {
        writeOutput({
          status: 'success',
          result: finalResponse,
          newSessionId: sessionId,
        });
      }

      saveHistory(agent.state.messages);
    } catch (err) {
      const errorMsg = err instanceof Error ? err.message : String(err);
      log(`Follow-up error: ${errorMsg}`);
      writeOutput({ status: 'error', result: null, error: errorMsg });
    }

    // Check for close/eoi signal after follow-up
    await inputStream.poll();
    if (inputStream.hasCloseSignal()) {
      log('Close signal received after follow-up, exiting');
      break;
    }
    if (inputStream.hasEndOfInput()) {
      log('End-of-input signal received after follow-up, exiting');
      break;
    }
  }
}

// ---- Main ----

// ---- Bootstrap mode ----
//
// When KUBECLAW_BOOTSTRAP_SKILL is set, this image is being run as a bootstrap
// Job for a new channel install (Stories 174-184). Instead of the normal agent
// loop, we:
//   - Load the named skill markdown as the system prompt
//   - Register the four superuser local_* tools (local_bash/read/write/edit)
//     plus a commit_channel_config IPC tool that hands off to the orchestrator
//   - Drive an agent loop that publishes assistant turns to the admin shell SSE
//     via Redis topic kubeclaw:bootstrap:<jobId>
//
// The skill customises this generic agent container in the running cluster —
// no separate channel image is built.

/**
 * Build a Redis URL with ACL auth for bootstrap mode. The bootstrap Job is
 * given REDIS_USERNAME + REDIS_ADMIN_PASSWORD env vars; we inject them into
 * the URL so the redis client authenticates. Required because Stories 5/146
 * locked Redis behind ACLs.
 */
function buildRedisUrlForBootstrap(): string {
  const base = process.env.REDIS_URL || 'redis://kubeclaw-redis:6379';
  const password = process.env.REDIS_ADMIN_PASSWORD;
  // The bootstrap pod is given REDIS_ADMIN_PASSWORD — despite the name, this
  // is actually the "orchestrator" ACL user's password (per the chart's
  // init-acl script: `user orchestrator on >$REDIS_ADMIN_PASSWORD`). Allow
  // override via REDIS_USERNAME for non-default deployments.
  const username =
    process.env.REDIS_USERNAME || (password ? 'orchestrator' : '');
  if (!password) return base;
  if (base.includes('@')) return base;
  const userPart = username ? encodeURIComponent(username) : '';
  return base.replace(
    /^(redis:\/\/)/,
    `$1${userPart}:${encodeURIComponent(password)}@`,
  );
}

async function waitForBootstrapCommitReply(
  redisUrl: string,
  replyChannel: string,
  timeoutMs: number,
): Promise<string> {
  return new Promise((resolve) => {
    let resolved = false;
    const sub = createClient({ url: redisUrl }) as RedisClientType;
    sub.on('error', () => {});
    sub.connect().then(() => {
      sub.subscribe(replyChannel, (msg: string) => {
        if (resolved) return;
        resolved = true;
        try {
          const data = JSON.parse(msg);
          sub.unsubscribe(replyChannel).catch(() => {});
          sub.quit().catch(() => {});
          if (data.ok) {
            resolve('Channel ready. Bootstrap complete.');
          } else {
            resolve(`Error from orchestrator: ${data.error}`);
          }
        } catch (err: any) {
          resolve(`Error parsing reply: ${err.message}`);
        }
      });
    });
    setTimeout(() => {
      if (resolved) return;
      resolved = true;
      sub.unsubscribe(replyChannel).catch(() => {});
      sub.quit().catch(() => {});
      resolve('Timeout waiting for orchestrator reply (60s).');
    }, timeoutMs);
  });
}

// How long the bootstrap agent waits for the admin to answer a question before
// giving up. Overridable for tests/non-interactive runs.
const ADMIN_REPLY_TIMEOUT_MS: number = (() => {
  const raw = process.env.KUBECLAW_BOOTSTRAP_ADMIN_REPLY_TIMEOUT_MS;
  if (raw) {
    const parsed = parseInt(raw, 10);
    if (!Number.isNaN(parsed) && parsed > 0) return parsed;
  }
  return 600_000;
})();

// Block until the admin publishes a reply on the admin->pod channel. The
// orchestrator's reply_to_bootstrap tool publishes { text } here. Mirrors
// waitForBootstrapCommitReply's subscriber lifecycle.
async function waitForAdminReply(
  redisUrl: string,
  channel: string,
  timeoutMs: number,
  /**
   * Runs once the subscription is confirmed. The question must be published
   * from here, not before: a reply that arrives between the question becoming
   * visible and this subscriber attaching is lost on pub/sub, and the admin
   * side still reports it forwarded (captured live 2026-09-02, cause 48).
   */
  onSubscribed?: () => Promise<void>,
): Promise<string> {
  return new Promise((resolve, reject) => {
    let settled = false;
    const sub = createClient({ url: redisUrl }) as RedisClientType;
    const cleanup = () => {
      sub.unsubscribe(channel).catch(() => {});
      sub.quit().catch(() => {});
    };
    sub.on('error', (err: Error) => {
      if (settled) return;
      settled = true;
      cleanup();
      reject(err);
    });
    sub
      .connect()
      .then(() =>
        sub.subscribe(channel, (msg: string) => {
          if (settled) return;
          try {
            const data = JSON.parse(msg) as { text?: string };
            if (typeof data.text !== 'string') return;
            settled = true;
            cleanup();
            resolve(data.text);
          } catch {
            // ignore malformed messages
          }
        }),
      )
      .then(() => onSubscribed?.())
      .catch((err: Error) => {
        if (settled) return;
        settled = true;
        cleanup();
        reject(err);
      });
    setTimeout(() => {
      if (settled) return;
      settled = true;
      cleanup();
      reject(new Error(`Timeout waiting for admin reply on ${channel}`));
    }, timeoutMs);
  });
}

/**
 * Build the `commit_channel_config` task-channel message published to
 * `kubeclaw:bootstrap-task:<jobId>`. Extracted as a pure function so the
 * upgrade-vs-initial-bootstrap branch selection (which lives entirely in
 * `upgradeFromPvc`'s presence — see processCommitChannelConfig in
 * src/k8s/ipc-redis-bootstrap.ts) has a unit test independent of the Redis/
 * Agent plumbing around it.
 *
 * `upgradeFromPvc` is orchestrator plumbing (read from
 * KUBECLAW_UPGRADE_FROM_PVC), never LLM-supplied — the agent's tool-call
 * arguments (`args`) never contain it.
 */
export function buildCommitChannelConfigMessage(
  args: Record<string, unknown>,
  jobId: string,
  upgradeFromPvc: string | undefined,
): Record<string, unknown> {
  return {
    type: 'commit_channel_config',
    bootstrapJobId: jobId,
    channel_type: args.channel_type,
    instance_name: args.instance_name,
    secret_data: args.secret_data,
    runtime_pvc_lock_hash: args.runtime_pvc_lock_hash,
    ...(upgradeFromPvc ? { upgradeFromPvc } : {}),
  };
}

async function runBootstrapMode(redis: RedisClientType): Promise<boolean> {
  const skillName = process.env.KUBECLAW_BOOTSTRAP_SKILL!;
  const jobId = process.env.KUBECLAW_BOOTSTRAP_JOB_ID || '';
  const instanceName = process.env.KUBECLAW_BOOTSTRAP_INSTANCE || '';
  const channelType = process.env.KUBECLAW_BOOTSTRAP_CHANNEL_TYPE || '';
  // Set only on upgrade Jobs (see runUpgrade in src/k8s/bootstrap-runner.ts).
  // Its presence, not its value, is what tells this container it is re-driving
  // an existing channel rather than installing a new one — plumbing only, never
  // shown to or decided by the LLM.
  const upgradeFromPvc = process.env.KUBECLAW_UPGRADE_FROM_PVC || undefined;
  const redisUrl = buildRedisUrlForBootstrap();

  if (!jobId || !instanceName || !channelType) {
    log(
      'ERROR: bootstrap mode requires KUBECLAW_BOOTSTRAP_JOB_ID, ' +
        'KUBECLAW_BOOTSTRAP_INSTANCE, KUBECLAW_BOOTSTRAP_CHANNEL_TYPE',
    );
    process.exit(1);
  }

  const skillPath = `/workspace/skills/${skillName}.md`;
  if (!fs.existsSync(skillPath)) {
    log(`ERROR: Skill file not found: ${skillPath}`);
    process.exit(1);
  }
  const skillMarkdown = fs.readFileSync(skillPath, 'utf-8');

  const bootstrapTopic = `kubeclaw:bootstrap:${jobId}`;
  const taskChannel = `kubeclaw:bootstrap-task:${jobId}`;
  const replyChannel = `kubeclaw:bootstrap-reply:${jobId}`;
  const adminChannel = `kubeclaw:bootstrap-admin:${jobId}`;

  async function publishToAdmin(text: string): Promise<void> {
    try {
      await redis.publish(
        bootstrapTopic,
        JSON.stringify({ type: 'agent', text }),
      );
    } catch (err: any) {
      log(`Warning: failed to publish to admin: ${err.message}`);
    }
  }

  await publishToAdmin(
    `Bootstrap started for channel ${channelType}/${instanceName}. Loading skill: ${skillName}`,
  );

  const systemPrompt = [
    skillMarkdown,
    '',
    `## Bootstrap context`,
    `Channel type:     ${channelType}`,
    `Instance name:    ${instanceName}`,
    `Bootstrap job ID: ${jobId}`,
    ...(upgradeFromPvc
      ? [
          `Mode:             UPGRADE of an existing, already-running channel ` +
            `(not a first-time install). Existing credentials are already ` +
            `available as environment variables in this container — check ` +
            `with local_bash before asking the admin for anything already set.`,
        ]
      : []),
    '',
    `## Mounted paths`,
    `  /workspace/skills/    — skill files`,
    `  /workspace/manifests/ — per-channel-type npm manifests`,
    `  /runtime              — writable runtime PVC; install packages and write channel-entry.js here`,
    '',
    `When credentials are gathered, validated, and the runtime PVC is ready,`,
    `call commit_channel_config to hand off to the orchestrator.`,
  ].join('\n');

  const commitTool: AgentTool = {
    name: 'commit_channel_config',
    label: 'Commit Channel Config',
    description:
      'Hand off the configured channel to the orchestrator. Call after all ' +
      'credentials are gathered/validated and the runtime PVC contains ' +
      'channel-entry.js and any installed node_modules.',
    parameters: Type.Object({
      channel_type: Type.String({
        description: 'Channel type (e.g. "telegram")',
      }),
      instance_name: Type.String({ description: 'Instance name' }),
      secret_data: Type.Record(Type.String(), Type.String(), {
        description: 'Credential key-value pairs to store in a K8s Secret',
      }),
      runtime_pvc_lock_hash: Type.String({
        description:
          'sha256 of canonical(package.json) + "\\n" + canonical(package-lock.json) ' +
          'on the runtime PVC. Advisory only — orchestrator independently verifies.',
      }),
    }),
    execute: async (_id, args) => {
      const a = args as Record<string, unknown>;
      await publishToAdmin(
        `Requesting hand-off for ${a.channel_type}/${a.instance_name}...`,
      );
      try {
        await redis.publish(
          taskChannel,
          JSON.stringify(
            buildCommitChannelConfigMessage(a, jobId, upgradeFromPvc),
          ),
        );
        const reply = await waitForBootstrapCommitReply(
          redisUrl,
          replyChannel,
          60_000,
        );
        return textResult(reply);
      } catch (err: any) {
        return textResult(`Error: ${err.message}`);
      }
    },
  };

  // Bootstrap tools = the four superuser local_* tools + commit_channel_config.
  // No execution-pod fan-out, no browser tools, no web tools — bootstrap runs
  // in a single pod with its runtime PVC as the only durable surface.
  const tools: AgentTool[] = [
    {
      name: 'ask_admin',
      label: 'Ask Admin',
      description:
        'Ask the admin operator a question (e.g. which port, an API token) ' +
        'and BLOCK until they answer. Returns the admin reply text. Use this ' +
        'whenever the skill tells you to ask the admin something; never guess ' +
        'a value the admin is supposed to provide.',
      parameters: Type.Object({
        question: Type.String({
          description:
            'The question to ask the admin operator. The returned value is ' +
            "the admin's answer.",
        }),
      }),
      execute: async (_id, params) => {
        const question = (params as { question: string }).question;
        try {
          const reply = await waitForAdminReply(
            redisUrl,
            adminChannel,
            ADMIN_REPLY_TIMEOUT_MS,
            async () => {
              // Only now -- the reply subscriber is attached.
              await redis.publish(
                bootstrapTopic,
                JSON.stringify({ type: 'question', text: question }),
              );
              log(`[bootstrap] ask_admin: ${question}`);
            },
          );
          log(`[bootstrap] admin replied: ${reply}`);
          return textResult(reply);
        } catch {
          return textResult(
            'Timed out waiting for admin reply. Abort the bootstrap and ' +
              'report the failure to the admin.',
          );
        }
      },
    },
    {
      name: 'local_bash',
      label: 'Local Bash',
      description:
        'Run a bash command in this bootstrap container. Use for npm ci, ' +
        'credential validation (curl), file inspection.',
      parameters: Type.Object({
        command: Type.String(),
        timeout: Type.Optional(Type.Number()),
      }),
      execute: async (_id, params) =>
        textResult(await localBash(params as Record<string, unknown>)),
    },
    {
      name: 'local_read',
      label: 'Local Read',
      description: "Read a file from this container's filesystem.",
      parameters: Type.Object({
        file_path: Type.String(),
        offset: Type.Optional(Type.Number()),
        limit: Type.Optional(Type.Number()),
      }),
      execute: async (_id, params) =>
        textResult(localRead(params as Record<string, unknown>)),
    },
    {
      name: 'local_write',
      label: 'Local Write',
      description:
        'Write a file to this container (creates parent dirs). Use to write ' +
        '/runtime/channel-entry.js, credential helpers, etc.',
      parameters: Type.Object({
        file_path: Type.String(),
        content: Type.String(),
      }),
      execute: async (_id, params) =>
        textResult(localWrite(params as Record<string, unknown>)),
    },
    {
      name: 'local_edit',
      label: 'Local Edit',
      description: 'Edit a file by find-and-replace on its contents.',
      parameters: Type.Object({
        file_path: Type.String(),
        old_string: Type.String(),
        new_string: Type.String(),
        replace_all: Type.Optional(Type.Boolean()),
      }),
      execute: async (_id, params) =>
        textResult(localEdit(params as Record<string, unknown>)),
    },
    commitTool,
  ];

  const model = buildModel();
  const agent = new Agent({
    initialState: { systemPrompt, model, tools, messages: [] },
    getApiKey: getApiKeyForProvider,
    streamFn: streamSimple,
  });

  let toolRounds = 0;
  let abortedOnRounds = false;
  let lastPublishedIndex = -1;

  agent.subscribe(async (event: AgentEvent) => {
    if (event.type === 'turn_end') {
      toolRounds++;
      if (toolRounds >= MAX_TOOL_ROUNDS) {
        log(
          `Max tool rounds (${MAX_TOOL_ROUNDS}) reached in bootstrap, aborting`,
        );
        // Record the abort so main() can exit non-zero. Without this the Job
        // reports Complete/exit 0 on a bootstrap that produced no channel,
        // making a failed bootstrap indistinguishable from a successful one.
        abortedOnRounds = true;
        agent.abort();
        return;
      }
      // Publish any new assistant messages since the last turn to the admin SSE.
      const messages = agent.state.messages;
      for (let i = lastPublishedIndex + 1; i < messages.length; i++) {
        const m = messages[i] as any;
        if (m.role === 'assistant' && Array.isArray(m.content)) {
          const text = m.content
            .filter((c: any) => c.type === 'text')
            .map((c: any) => c.text)
            .join('');
          if (text) {
            log(`[bootstrap] assistant: ${text}`);
            await publishToAdmin(text);
          }
        }
      }
      lastPublishedIndex = messages.length - 1;
    }
  });

  const initialPrompt =
    `Please set up the ${channelType} channel for instance "${instanceName}". ` +
    `Follow the skill instructions: install any required packages onto /runtime, ` +
    `write the channel-entry.js, gather credentials, validate them, then call ` +
    `commit_channel_config.`;

  try {
    await agent.prompt(initialPrompt);
    log('Bootstrap agent loop complete');
  } catch (err: any) {
    log(`Bootstrap error: ${err.message}`);
    await publishToAdmin(`Bootstrap error: ${err.message}`);
    return false;
  }
  return !abortedOnRounds;
}

async function main(): Promise<void> {
  installProxyDispatcher();
  // Bootstrap mode short-circuit — when KUBECLAW_BOOTSTRAP_SKILL is set, this
  // image runs as a channel bootstrap Job (Stories 174-184). Skip stdin/IPC
  // setup entirely and drive the skill-loaded agent loop directly.
  if (process.env.KUBECLAW_BOOTSTRAP_SKILL) {
    const redisUrl = buildRedisUrlForBootstrap();
    const redis = createClient({ url: redisUrl }) as RedisClientType;
    redis.on('error', (err) => log(`Redis error: ${err.message}`));
    await redis.connect();
    log('Redis connected (bootstrap mode)');
    let bootstrapOk = false;
    try {
      bootstrapOk = await runBootstrapMode(redis);
    } finally {
      try {
        await redis.quit();
      } catch {
        /* best effort */
      }
    }
    // Explicit exit required: lingering Redis subscriber handles from ask_admin
    // keep the Node event loop alive after main() returns, preventing the
    // bootstrap container from terminating and thus blocking the Job from Completing.
    // Exit code reflects whether the bootstrap actually succeeded -- exiting 0
    // after aborting on MAX_TOOL_ROUNDS reported a failed bootstrap as Complete.
    process.exit(bootstrapOk ? 0 : 1);
  }

  let containerInput: ContainerInput;
  try {
    const stdinData = await readStdin();
    containerInput = JSON.parse(stdinData);
    try {
      fs.unlinkSync('/tmp/input.json');
    } catch {
      /* may not exist */
    }
    log(`Received input for group: ${containerInput.groupFolder}`);
  } catch (err) {
    writeOutput({
      status: 'error',
      result: null,
      error: `Failed to parse input: ${err instanceof Error ? err.message : String(err)}`,
    });
    process.exit(1);
  }

  // Merge secrets into process.env for API key resolution
  for (const [key, value] of Object.entries(containerInput.secrets || {})) {
    process.env[key] = value;
  }

  // Connect Redis
  const redisUrl = process.env.REDIS_URL || 'redis://kubeclaw-redis:6379';
  const jobId = process.env.KUBECLAW_JOB_ID || '';

  const redis = createClient({ url: redisUrl }) as RedisClientType;
  redis.on('error', (err) => log(`Redis error: ${err.message}`));
  await redis.connect();
  log('Redis connected');

  // Connect RedisIPCClient for output publishing (K8s mode)
  if (jobId) {
    try {
      redisIpcClient = new RedisIPCClient(
        redisUrl,
        containerInput.groupFolder,
        containerInput.chatJid,
        containerInput.isMain,
        jobId,
      );
      await redisIpcClient.connect();
      log('Redis IPC output connected');
    } catch (err) {
      log(
        `Warning: failed to connect Redis IPC output: ${err instanceof Error ? err.message : String(err)}`,
      );
      redisIpcClient = null;
    }
  }

  const inputStream = new InputStreamManager(redis, jobId || 'local');

  try {
    await runAgentLoop(containerInput, redis, inputStream, jobId);
  } finally {
    await redisIpcClient?.disconnect().catch(() => {});
    await redis.disconnect().catch(() => {});
  }
}

// Only run the agent loop when executed as the process entrypoint (node dist/index.js).
// Guarded so unit tests can import this module without triggering main().
const invokedDirectly =
  process.argv[1] !== undefined &&
  import.meta.url === pathToFileURL(process.argv[1]).href;
if (invokedDirectly) {
  main().catch((err) => {
    console.error('[agent-runner] Fatal error:', err);
    process.exit(1);
  });
}

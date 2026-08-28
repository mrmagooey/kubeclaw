import http from 'http';
import { URL } from 'url';
import * as net from 'net';
import * as fs from 'fs';
import * as path from 'path';

const LOCK_FILE = path.join(process.cwd(), 'e2e', '.mock-llm-lock');
const PID_FILE = path.join(process.cwd(), 'e2e', '.mock-llm-pid');
// Cross-process consumer count for the one shared mock LLM server. Every
// e2e test *file* gets its own module instance of this file (vitest
// isolates modules per file), but only one instance ever wins the real
// bind on the port — the rest are "shadow" instances that just reuse it.
// The in-memory usageCount below only reflects a single instance's own
// calls, so it can't tell the real owner "other files are still using the
// server" when that owner's own tests finish first. This file-backed
// counter is the cross-process signal that fixes that.
// ponytail: plain read-modify-write on a text file, not a real semaphore —
// good enough for a local test harness with a handful of concurrent forks.
// Replace with a proper lock/IPC primitive if this ever races in practice.
const REFCOUNT_FILE = path.join(process.cwd(), 'e2e', '.mock-llm-refcount');

// Stored as one PID per line, NOT a bare count. A bare count leaks: if a run is
// killed (Ctrl-C, a harness stopping a background job, a crashed fork) its
// decrement never happens, the count never returns to 0, and from then on every
// owner teardown burns the full 30s wait below — permanently, across runs, until
// someone deletes the file by hand. Observed exactly that: a leaked count of 3.
// PIDs are self-healing because a dead holder can be detected and dropped.
function livePids(): number[] {
  let raw: string;
  try {
    raw = fs.readFileSync(REFCOUNT_FILE, 'utf-8');
  } catch {
    return [];
  }
  const pids = raw
    .split('\n')
    .map((l) => parseInt(l.trim(), 10))
    .filter((n) => Number.isInteger(n) && n > 0);
  return pids.filter((pid) => {
    try {
      process.kill(pid, 0); // existence check only, sends no signal
      return true;
    } catch {
      return false; // holder died without releasing — drop it
    }
  });
}

function writePids(pids: number[]): void {
  try {
    if (pids.length === 0) fs.unlinkSync(REFCOUNT_FILE);
    else fs.writeFileSync(REFCOUNT_FILE, pids.join('\n'));
  } catch {}
}

function readRefCount(): number {
  return livePids().length;
}

function bumpRefCount(delta: number): number {
  const pids = livePids();
  const self = process.pid;
  if (delta > 0) {
    if (!pids.includes(self)) pids.push(self);
  } else if (delta < 0) {
    const i = pids.indexOf(self);
    if (i !== -1) pids.splice(i, 1);
  }
  writePids(pids);
  return pids.length;
}

export interface MockResponseTemplate {
  role: 'assistant';
  content: string;
}

export interface MockToolCallDef {
  name: string;
  arguments: Record<string, unknown>;
}

let pendingToolCalls: MockToolCallDef[] = [];
let toolCallIdCounter = 0;

export function queueToolCallResponse(def: MockToolCallDef): void {
  pendingToolCalls.push(def);
}

export function clearToolCallQueue(): void {
  pendingToolCalls = [];
  toolCallIdCounter = 0;
}

export interface MockLLMConfig {
  port: number;
  responses: Record<string, MockResponseTemplate>;
  defaultResponse: MockResponseTemplate;
  delay?: number;
  errorRate?: number;
}

let server: http.Server | null = null;
let serverRunning = false;
let config: MockLLMConfig | null = null;
let usageCount = 0;

const DEFAULT_RESPONSES: Record<string, MockResponseTemplate> = {
  default: {
    role: 'assistant',
    content: "Hello! I'm your KubeClaw assistant. How can I help you today?",
  },
  greeting: {
    role: 'assistant',
    content: 'Hi there! Nice to meet you!',
  },
  help: {
    role: 'assistant',
    content: "I'm here to help! What would you like to do?",
  },
  error: {
    role: 'assistant',
    content: "I'm sorry, I encountered an error processing your request.",
  },
};

export function createMockLLMServer(
  overrides: Partial<MockLLMConfig> = {},
): MockLLMConfig {
  config = {
    port: 11434,
    responses: DEFAULT_RESPONSES,
    defaultResponse: DEFAULT_RESPONSES.default,
    delay: 0,
    errorRate: 0,
    ...overrides,
  };
  return config;
}

function findMatchingResponse(
  messages: { content?: string; role?: string }[],
): string {
  if (!config) return JSON.stringify(DEFAULT_RESPONSES.default);

  const lastMessage =
    messages[messages.length - 1]?.content?.toLowerCase() || '';

  for (const [key, response] of Object.entries(config.responses)) {
    if (key !== 'default' && lastMessage.includes(key)) {
      return JSON.stringify(response);
    }
  }

  return JSON.stringify(config.defaultResponse);
}

function handleChatCompletions(
  req: http.IncomingMessage,
  res: http.ServerResponse,
): void {
  if (config?.errorRate && Math.random() < config.errorRate) {
    res.writeHead(500, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify({ error: 'Internal server error' }));
    return;
  }

  let body = '';
  req.on('data', (chunk) => (body += chunk));
  req.on('end', () => {
    try {
      const data = JSON.parse(body);
      const messages = data.messages || [];

      let response: object;

      if (pendingToolCalls.length > 0) {
        const toolCall = pendingToolCalls.shift()!;
        const callId = `call_mock_${String(++toolCallIdCounter).padStart(3, '0')}`;
        response = {
          id: `mock-chat-${Date.now()}`,
          object: 'chat.completion',
          created: Math.floor(Date.now() / 1000),
          model: data.model || 'test/model',
          choices: [
            {
              index: 0,
              message: {
                role: 'assistant',
                content: null,
                tool_calls: [
                  {
                    id: callId,
                    type: 'function',
                    function: {
                      name: toolCall.name,
                      arguments: JSON.stringify(toolCall.arguments),
                    },
                  },
                ],
              },
              finish_reason: 'tool_calls',
            },
          ],
          usage: {
            prompt_tokens: 10,
            completion_tokens: 20,
            total_tokens: 30,
          },
        };
      } else {
        const responseContent = findMatchingResponse(messages);
        response = {
          id: `mock-chat-${Date.now()}`,
          object: 'chat.completion',
          created: Math.floor(Date.now() / 1000),
          model: data.model || 'test/model',
          choices: [
            {
              index: 0,
              message: JSON.parse(responseContent),
              finish_reason: 'stop',
            },
          ],
          usage: {
            prompt_tokens: 10,
            completion_tokens: 20,
            total_tokens: 30,
          },
        };
      }

      const sendResponse = () => {
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify(response));
      };

      if (config?.delay) {
        setTimeout(sendResponse, config.delay);
      } else {
        sendResponse();
      }
    } catch (e) {
      res.writeHead(400, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ error: 'Invalid request body' }));
    }
  });
}

function handleModels(
  req: http.IncomingMessage,
  res: http.ServerResponse,
): void {
  const models = {
    object: 'list',
    data: [
      {
        id: 'test/model',
        object: 'model',
        created: 1700000000,
        owned_by: 'test',
      },
      {
        id: 'test/fast-model',
        object: 'model',
        created: 1700000000,
        owned_by: 'test',
      },
    ],
  };

  res.writeHead(200, { 'Content-Type': 'application/json' });
  res.end(JSON.stringify(models));
}

function checkPortInUse(port: number): Promise<boolean> {
  return new Promise((resolve) => {
    const server = net.createServer();
    server.once('error', (err: NodeJS.ErrnoException) => {
      if (err.code === 'EADDRINUSE') {
        resolve(true);
      } else {
        resolve(false);
      }
    });
    server.once('listening', () => {
      server.close();
      resolve(false);
    });
    server.listen(port);
  });
}

async function isMockServerRunning(port: number): Promise<boolean> {
  try {
    // MUST have a timeout. Node's fetch has none by default, and this probe
    // gates startMockLLMServer(): a port that is bound but not answering
    // (a server mid-close, a half-open socket left by a killed fork) makes
    // this hang forever and the whole run stalls with no output. Observed as
    // a parallel run that sat idle until the outer harness killed it.
    const response = await fetch(`http://localhost:${port}/health`, {
      signal: AbortSignal.timeout(3000),
    });
    return response.ok;
  } catch {
    return false;
  }
}

async function acquireLock(port: number): Promise<boolean> {
  try {
    if (fs.existsSync(LOCK_FILE)) {
      const pid = parseInt(fs.readFileSync(LOCK_FILE, 'utf-8'), 10);
      try {
        process.kill(pid, 0);
        const isRunning = await isMockServerRunning(port);
        if (isRunning) {
          console.log(`[Mock LLM] Server already running (PID: ${pid})`);
          return false;
        }
      } catch {
        console.log(`[Mock LLM] Stale lock file, PID ${pid} no longer exists`);
      }
      fs.unlinkSync(LOCK_FILE);
    }
    fs.writeFileSync(LOCK_FILE, String(process.pid));
    return true;
  } catch {
    return false;
  }
}

function releaseLock(): void {
  try {
    if (fs.existsSync(LOCK_FILE)) {
      const pid = parseInt(fs.readFileSync(LOCK_FILE, 'utf-8'), 10);
      if (pid === process.pid) {
        fs.unlinkSync(LOCK_FILE);
      }
    }
  } catch {}
}

export async function startMockLLMServer(
  overrides: Partial<MockLLMConfig> = {},
): Promise<number> {
  const port = overrides.port || 11434;

  if (serverRunning && server) {
    usageCount++;
    bumpRefCount(1);
    console.log(
      `[Mock LLM] Server already running in this process, reusing (count: ${usageCount})`,
    );
    return config?.port || port;
  }

  const mockAlreadyRunning = await isMockServerRunning(port);
  if (mockAlreadyRunning) {
    console.log(`[Mock LLM] Server already running on port ${port}, reusing`);
    serverRunning = true;
    usageCount = 1;
    bumpRefCount(1);
    config = createMockLLMServer(overrides);
    return port;
  }

  const gotLock = await acquireLock(port);
  if (!gotLock) {
    console.log(
      `[Mock LLM] Another process started server on port ${port}, waiting for it...`,
    );
    await new Promise((r) => setTimeout(r, 2000));
    const verifyRunning = await isMockServerRunning(port);
    if (verifyRunning) {
      serverRunning = true;
      usageCount = 1;
      bumpRefCount(1);
      config = createMockLLMServer(overrides);
      return port;
    }
  }

  // We're establishing a brand-new real server. Register ourselves as a
  // holder — do NOT reset the file.
  //
  // This used to `writeFileSync(REFCOUNT_FILE, '0')` "in case a previous run
  // left a stale value behind". That was a leftover from the bare-count era
  // and it is both redundant and actively harmful now that holders are PIDs:
  //   - redundant, because livePids() already drops dead holders, which is the
  //     whole reason the scheme moved to PIDs;
  //   - harmful, because it erases the registrations of forks that are using
  //     the server RIGHT NOW. Measured in a parallel run: one fork took this
  //     path, wiped a peer's PID, then saw refcount 0 at teardown and closed
  //     the shared server out from under it — mock-llm-toolcall.test.ts failed
  //     all 6 tests with "fetch failed".
  // It also never registered the owner itself, so the owner was invisible to
  // its own refcount.
  bumpRefCount(1);

  config = createMockLLMServer(overrides);

  return new Promise((resolve, reject) => {
    server = http.createServer((req, res) => {
      const url = new URL(req.url || '/', `http://localhost:${config?.port}`);

      res.setHeader('Access-Control-Allow-Origin', '*');
      res.setHeader('Access-Control-Allow-Methods', 'GET, POST, OPTIONS');
      res.setHeader(
        'Access-Control-Allow-Headers',
        'Content-Type, Authorization',
      );

      if (req.method === 'OPTIONS') {
        res.writeHead(204);
        res.end();
        return;
      }

      if (url.pathname === '/v1/chat/completions' && req.method === 'POST') {
        handleChatCompletions(req, res);
      } else if (url.pathname === '/v1/models' && req.method === 'GET') {
        handleModels(req, res);
      } else if (url.pathname === '/health' && req.method === 'GET') {
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ status: 'ok' }));
      } else if (url.pathname === '/control/queue-tool-call' && req.method === 'POST') {
        let body = '';
        req.on('data', (chunk) => (body += chunk));
        req.on('end', () => {
          try {
            const def = JSON.parse(body) as MockToolCallDef;
            queueToolCallResponse(def);
            res.writeHead(200, { 'Content-Type': 'application/json' });
            res.end(JSON.stringify({ queued: true, queueLength: pendingToolCalls.length }));
          } catch {
            res.writeHead(400, { 'Content-Type': 'application/json' });
            res.end(JSON.stringify({ error: 'Invalid request body' }));
          }
        });
      } else if (url.pathname === '/control/identity' && req.method === 'GET') {
        // Identity beacon. LIVE_BASE_URL defaults to http://localhost:11434/v1
        // (Ollama's default) — the exact port this mock binds. Without a way to
        // tell them apart, probeLiveLlm() sees the mock answering /models,
        // concludes a real provider is present, and lets provider-dependent
        // tests run against canned replies. Whether that happened depended on
        // which other files were in the run, making results irreproducible.
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ mockLlmServer: true }));
      } else if (url.pathname === '/control/clear' && req.method === 'POST') {
        clearResponseTemplates();
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ cleared: true }));
      } else if (url.pathname === '/control/set-response-template' && req.method === 'POST') {
        let body = '';
        req.on('data', (chunk) => (body += chunk));
        req.on('end', () => {
          try {
            const { key, response } = JSON.parse(body) as {
              key: string;
              response: MockResponseTemplate;
            };
            setResponseTemplate(key, response);
            res.writeHead(200, { 'Content-Type': 'application/json' });
            res.end(JSON.stringify({ set: true }));
          } catch {
            res.writeHead(400, { 'Content-Type': 'application/json' });
            res.end(JSON.stringify({ error: 'Invalid request body' }));
          }
        });
      } else {
        res.writeHead(404, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ error: 'Not found' }));
      }
    });

    server.on('error', async (err: NodeJS.ErrnoException) => {
      if (err.code === 'EADDRINUSE') {
        // Another fork won the race and is already listening; reuse it
        server = null;
        serverRunning = true;
        usageCount = 1;
        bumpRefCount(1);
        console.log(
          `[Mock LLM] Port ${port} already in use (race), reusing`,
        );
        resolve(port);
      } else {
        reject(err);
      }
    });

    const port = config?.port || 11434;
    server.listen(port, () => {
      serverRunning = true;
      bumpRefCount(1);
      console.log(`[Mock LLM] Server running on port ${port}`);
      resolve(port);
    });
  });
}

export async function stopMockLLMServer(): Promise<void> {
  usageCount--;

  if (usageCount > 0) {
    // Still in use *within this process* — we remain a holder, so do NOT
    // release our shared registration yet. Releasing here would advertise us
    // as finished while we keep issuing requests, letting a peer close the
    // shared server out from under us.
    console.log(
      `[Mock LLM] Server still in use (count: ${usageCount}), not stopping`,
    );
    return;
  }

  const remaining = bumpRefCount(-1);

  if (!server) {
    // Shadow instance — we never held the real listener, nothing to close.
    serverRunning = false;
    releaseLock();
    return;
  }

  // We hold the real listener. Other concurrently-running e2e test files
  // may still be relying on it (see REFCOUNT_FILE comment above) — wait
  // for them to release their share before tearing down the one shared
  // server out from under them.
  const deadline = Date.now() + 30_000;
  let count = remaining;
  while (count > 0 && Date.now() < deadline) {
    await new Promise((r) => setTimeout(r, 200));
    count = readRefCount();
  }
  if (count > 0) {
    console.warn(
      `[Mock LLM] Timed out waiting for ${count} other consumer(s) to finish; closing anyway`,
    );
  }

  return new Promise((resolve) => {
    server!.close(() => {
      server = null;
      serverRunning = false;
      releaseLock();
      try {
        fs.unlinkSync(REFCOUNT_FILE);
      } catch {}
      console.log('[Mock LLM] Server stopped');
      resolve();
    });
  });
}

process.on('exit', () => {
  releaseLock();
});

process.on('SIGINT', () => {
  releaseLock();
  process.exit(0);
});

export function setResponseTemplate(
  key: string,
  response: MockResponseTemplate,
): void {
  if (config) {
    config.responses[key] = response;
  }
}

export function clearResponseTemplates(): void {
  if (config) {
    config.responses = { ...DEFAULT_RESPONSES };
  }
  clearToolCallQueue();
}

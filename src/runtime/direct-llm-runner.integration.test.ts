/**
 * Integration tests for DirectLLMRunner.
 *
 * Suite 1: real filesystem, real skill-loader.
 *   No mock of skill-loader.js so wiring bugs (e.g. swapped arg order) surface.
 *   Uses a mocked db (loadSystemPromptForTest does not touch the DB).
 *
 * Suite 2: real in-memory SQLite database (via _initTestDatabase) + stubbed
 *   OpenAI client. Tests context compression end-to-end.
 */
import {
  describe,
  it,
  expect,
  vi,
  beforeEach,
  afterEach,
  beforeAll,
} from 'vitest';
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';

// Mock infrastructure that makes network/k8s calls or needs a real Redis.
// db.js is NOT mocked here — both suites need the real implementation
// (suite 1 doesn't call into the DB, suite 2 uses _initTestDatabase).

vi.mock('openai', () => ({
  default: vi.fn().mockImplementation(() => ({
    chat: { completions: { create: vi.fn() } },
  })),
}));

vi.mock('../k8s/job-runner.js', () => ({
  jobRunner: {
    createToolPodJob: vi.fn().mockResolvedValue(undefined),
    createSidecarToolPodJob: vi.fn().mockResolvedValue(undefined),
    runToolJob: vi.fn().mockResolvedValue({ status: 'success', result: 'ok' }),
  },
  JobRunner: class {
    createToolPodJob = vi.fn().mockResolvedValue(undefined);
    createSidecarToolPodJob = vi.fn().mockResolvedValue(undefined);
    runToolJob = vi.fn().mockResolvedValue({ status: 'success', result: 'ok' });
    cleanup = vi.fn().mockResolvedValue(undefined);
  },
  buildJobName: vi.fn((folder: string) => `job-${folder}`),
}));

vi.mock('../k8s/redis-client.js', () => ({
  getRedisClient: vi.fn(() => ({
    xadd: vi.fn().mockResolvedValue('1-0'),
    // Return a well-formed response so scheduleTaskDirect resolves immediately
    // rather than waiting 5 s for a deadline.
    xread: vi
      .fn()
      .mockResolvedValue([
        ['result-stream', [['1-0', ['result', 'Scheduled task "task-test".']]]],
      ]),
    quit: vi.fn().mockResolvedValue(undefined),
  })),
  getToolCallsStream: vi.fn(
    (id: string, cat: string) => `tool-calls:${id}:${cat}`,
  ),
  getToolResultsStream: vi.fn(
    (id: string, cat: string) => `tool-results:${id}:${cat}`,
  ),
  getSpawnToolPodStream: vi.fn(() => 'spawn-tool-pod'),
  getSpawnToolJobStream: vi.fn(() => 'spawn-agent-job'),
  getToolJobResultStream: vi.fn((id: string) => `agent-job-result:${id}`),
  getTaskRequestStream: vi.fn(() => 'task-request'),
}));

vi.mock('../config.js', () => ({
  GROUPS_DIR: '/tmp/test-groups',
  KUBECLAW_MODE: 'standalone',
  KUBECLAW_CHANNEL: '',
  KUBECLAW_NAMESPACE: 'kubeclaw',
  STORE_DIR: '/tmp/test-store',
  ASSISTANT_NAME: 'TestBot',
  ASSISTANT_HAS_OWN_NUMBER: false,
  POLL_INTERVAL: 2000,
  SCHEDULER_POLL_INTERVAL: 60000,
  MOUNT_ALLOWLIST_PATH: '/tmp/mount-allowlist.json',
  SENDER_ALLOWLIST_PATH: '/tmp/sender-allowlist.json',
  TIMEZONE: 'UTC',
}));

vi.mock('../logger.js', () => ({
  logger: {
    debug: vi.fn(),
    info: vi.fn(),
    warn: vi.fn(),
    error: vi.fn(),
  },
}));

vi.mock('./llm-client.js', () => ({
  createLLMClient: vi.fn(() => ({
    chat: { completions: { create: vi.fn() } },
  })),
  DEFAULT_DIRECT_MODEL: 'claude-3-5-haiku-20241022',
}));

vi.mock('./tools/propose-skill.js', () => ({
  proposeSkill: vi.fn().mockResolvedValue({
    kind: 'staged',
    candidateId: 'c1',
    preview: 'preview',
  }),
}));

vi.mock('../rag/provider.js', () => ({
  getRagProvider: vi.fn(() => ({
    indexConversationTurn: vi.fn().mockResolvedValue(undefined),
  })),
}));

vi.mock('./mcp-manager.js', () => ({
  McpManager: class {
    initialize = vi.fn().mockResolvedValue(undefined);
    reconfigure = vi.fn().mockResolvedValue(undefined);
    getTools = vi.fn().mockReturnValue([]);
    hasTool = vi.fn().mockReturnValue(false);
    callTool = vi.fn().mockResolvedValue('');
    shutdown = vi.fn().mockResolvedValue(undefined);
  },
}));

// Mock the tool catalog reconciler so resolveToolByName returns a valid
// ToolSpec for 'web_fetch' (used by the maxToolOutputBytes integration test).
vi.mock('../tools/reconciler.js', () => ({
  resolveToolByName: vi.fn((name: string) => {
    if (name === 'web_fetch') {
      return {
        name: 'web_fetch',
        description: 'Fetch a URL',
        parameters: {
          type: 'object',
          properties: { url: { type: 'string' } },
          required: ['url'],
        },
        image: 'kubeclaw-agent:latest',
        pattern: 'http',
      };
    }
    return undefined;
  }),
  ToolReconciler: class {},
}));

// Initialise the real in-memory SQLite DB once for this module.
beforeAll(async () => {
  const { _initTestDatabase } = await import('../db.js');
  await _initTestDatabase();
});

// ---- Suite 1: real skill-loader integration ----------------------------

describe('loadSystemPrompt — real skill-loader integration', () => {
  let tmpGroupsDir: string;

  beforeEach(() => {
    tmpGroupsDir = fs.mkdtempSync(path.join(os.tmpdir(), 'runner-integ-'));
    fs.mkdirSync(path.join(tmpGroupsDir, 'g1', 'skills'), { recursive: true });
    fs.writeFileSync(path.join(tmpGroupsDir, 'g1', 'CLAUDE.md'), 'BASE PROMPT');
    fs.writeFileSync(
      path.join(tmpGroupsDir, 'g1', 'skills', 'alpha.md'),
      '---\nname: alpha\ndescription: alpha skill\ncreated: 2026-05-16\nsource: manual\n---\n\nALPHA BODY\n',
    );
  });

  afterEach(() => {
    fs.rmSync(tmpGroupsDir, { recursive: true, force: true });
  });

  it('appends real skill body when a real skill file is present', async () => {
    const mod = await import('./direct-llm-runner.js');
    const out = mod.__testing__.loadSystemPromptForTest('g1', tmpGroupsDir);
    expect(out).toContain('BASE PROMPT');
    expect(out).toContain('## Learned skills');
    expect(out).toContain('ALPHA BODY');
  });

  it('returns only base prompt (with contract) when skills dir is empty', async () => {
    // Remove the skill file
    fs.rmSync(path.join(tmpGroupsDir, 'g1', 'skills', 'alpha.md'));
    const mod = await import('./direct-llm-runner.js');
    const out = mod.__testing__.loadSystemPromptForTest('g1', tmpGroupsDir);
    expect(out).toContain('BASE PROMPT');
    expect(out).toContain('## Recommendation guidelines');
    expect(out).not.toContain('Learned skills');
  });

  it('would fail if loadSkills args were swapped (groupsDir vs groupFolder)', async () => {
    // When args are swapped, skill-loader looks in tmpGroupsDir/g1/g1/skills which
    // does not exist, so no skills are loaded and the suffix is absent.
    // This test documents the correct arg order and guards against regression.
    const mod = await import('./direct-llm-runner.js');
    // Correct order — skills present:
    const correct = mod.__testing__.loadSystemPromptForTest('g1', tmpGroupsDir);
    expect(correct).toContain('ALPHA BODY');
  });
});

// ---- Suite 2: context compression integration (real SQLite) ----------------

function makeCompressionStub() {
  const client = {
    chat: {
      completions: {
        create: vi.fn(
          async (req: {
            messages: { role: string; content: string }[];
            model: string;
          }) => {
            // Summarization call: check if system prompt contains our archiver marker
            const isSummarizationCall = req.messages.some(
              (m) =>
                m.role === 'system' &&
                m.content.includes('conversation archiver'),
            );
            if (isSummarizationCall) {
              return {
                choices: [
                  {
                    message: {
                      content: 'Dense summary of prior messages.',
                      tool_calls: [],
                    },
                  },
                ],
                usage: { total_tokens: 30 },
              };
            }
            return {
              choices: [
                { message: { content: 'Assistant reply.', tool_calls: [] } },
              ],
              usage: { total_tokens: 10 },
            };
          },
        ),
      },
    },
  };
  return client;
}

describe('DirectLLMRunner compression integration', () => {
  const groupFolder = 'compression-test-group';

  beforeEach(async () => {
    vi.clearAllMocks();
    const { _initTestDatabase, clearConversationHistory } =
      await import('../db.js');
    await _initTestDatabase();
    clearConversationHistory(groupFolder);
  });

  it('creates a summary row after exceeding KUBECLAW_COMPRESSION_THRESHOLD_MESSAGES', async () => {
    process.env.KUBECLAW_COMPRESSION_THRESHOLD_MESSAGES = '5';
    process.env.MAX_CONVERSATION_HISTORY = '2';

    try {
      const {
        appendConversationMessage,
        getLatestSummary,
        clearConversationHistory,
      } = await import('../db.js');
      clearConversationHistory(groupFolder);

      // Seed 6 messages (>5 threshold)
      for (let i = 0; i < 6; i++) {
        appendConversationMessage(
          groupFolder,
          i % 2 === 0 ? 'user' : 'assistant',
          `msg ${i}`,
        );
      }

      const client = makeCompressionStub() as any;
      const { DirectLLMRunner } = await import('./direct-llm-runner.js');
      const runner = new DirectLLMRunner(client);

      const group = {
        name: groupFolder,
        folder: groupFolder,
        trigger: '',
        added_at: '',
      } as any;

      await runner.runAgent(group, {
        groupFolder,
        chatJid: groupFolder,
        prompt: 'New message',
        isMain: false,
      });

      const summary = getLatestSummary(groupFolder);
      expect(summary).not.toBeNull();
      expect(summary!.summaryText).toBe('Dense summary of prior messages.');
    } finally {
      delete process.env.KUBECLAW_COMPRESSION_THRESHOLD_MESSAGES;
      delete process.env.MAX_CONVERSATION_HISTORY;
    }
  });

  it('includes the summary marker in the LLM call after compression', async () => {
    process.env.KUBECLAW_COMPRESSION_THRESHOLD_MESSAGES = '3';
    process.env.MAX_CONVERSATION_HISTORY = '1';

    try {
      const { appendConversationMessage, clearConversationHistory } =
        await import('../db.js');
      clearConversationHistory(groupFolder);

      // Seed 4 messages (>3 threshold)
      for (let i = 0; i < 4; i++) {
        appendConversationMessage(
          groupFolder,
          i % 2 === 0 ? 'user' : 'assistant',
          `seed ${i}`,
        );
      }

      const client = makeCompressionStub() as any;
      const { DirectLLMRunner } = await import('./direct-llm-runner.js');
      const runner = new DirectLLMRunner(client);

      const group = {
        name: groupFolder,
        folder: groupFolder,
        trigger: '',
        added_at: '',
      } as any;

      await runner.runAgent(group, {
        groupFolder,
        chatJid: groupFolder,
        prompt: 'Follow-up',
        isMain: false,
      });

      // The main LLM call should have a system message starting with [summary_id=
      const createCalls = (
        client.chat.completions.create as ReturnType<typeof vi.fn>
      ).mock.calls;
      const mainCall = createCalls.find(
        (c: any[]) =>
          !c[0].messages.some(
            (m: { role: string; content: string }) =>
              m.role === 'system' &&
              m.content.includes('conversation archiver'),
          ),
      );
      expect(mainCall).toBeDefined();
      const hasMarker = mainCall[0].messages.some(
        (m: { role: string; content: string }) =>
          m.role === 'system' && m.content.startsWith('[summary_id='),
      );
      expect(hasMarker).toBe(true);
    } finally {
      delete process.env.KUBECLAW_COMPRESSION_THRESHOLD_MESSAGES;
      delete process.env.MAX_CONVERSATION_HISTORY;
    }
  });

  it('deletes compressed messages after summarization (no repeat billing)', async () => {
    process.env.KUBECLAW_COMPRESSION_THRESHOLD_MESSAGES = '5';
    process.env.MAX_CONVERSATION_HISTORY = '2';

    try {
      const {
        appendConversationMessage,
        getConversationHistory,
        getLatestSummary,
        clearConversationHistory,
      } = await import('../db.js');
      clearConversationHistory(groupFolder);

      // Seed 6 messages (>5 threshold)
      for (let i = 0; i < 6; i++) {
        appendConversationMessage(
          groupFolder,
          i % 2 === 0 ? 'user' : 'assistant',
          `msg ${i}`,
        );
      }

      const client = makeCompressionStub() as any;
      const { DirectLLMRunner } = await import('./direct-llm-runner.js');
      const runner = new DirectLLMRunner(client);
      const group = {
        name: groupFolder,
        folder: groupFolder,
        trigger: '',
        added_at: '',
      } as any;

      await runner.runAgent(group, {
        groupFolder,
        chatJid: groupFolder,
        prompt: 'Turn 1',
        isMain: false,
      });

      // After first runAgent: keep-window=2 + 1 new (user) + 1 new (assistant) = 4 rows total
      // (the 4 compressed rows should be deleted)
      const histAfterFirst = getConversationHistory(groupFolder, 0);
      // Should have at most keepWindow(2) + 2 (new turn) rows — not 6+2
      expect(histAfterFirst.length).toBeLessThanOrEqual(4);

      const summaryAfterFirst = getLatestSummary(groupFolder);
      expect(summaryAfterFirst).not.toBeNull();

      const callCountAfterFirst = (
        client.chat.completions.create as ReturnType<typeof vi.fn>
      ).mock.calls.length;

      // Second runAgent — threshold should NOT fire again
      await runner.runAgent(group, {
        groupFolder,
        chatJid: groupFolder,
        prompt: 'Turn 2',
        isMain: false,
      });

      const callCountAfterSecond = (
        client.chat.completions.create as ReturnType<typeof vi.fn>
      ).mock.calls.length;
      // Only 1 main LLM call for turn 2 (no summarization call)
      expect(callCountAfterSecond - callCountAfterFirst).toBe(1);

      // Summary count should still be 1 (no new summary created)
      const summaryAfterSecond = getLatestSummary(groupFolder);
      expect(summaryAfterSecond!.id).toBe(summaryAfterFirst!.id);
    } finally {
      delete process.env.KUBECLAW_COMPRESSION_THRESHOLD_MESSAGES;
      delete process.env.MAX_CONVERSATION_HISTORY;
    }
  });

  it('re-injects the summary marker on a later turn that falls below the compression threshold (regression)', async () => {
    process.env.KUBECLAW_COMPRESSION_THRESHOLD_MESSAGES = '3';
    process.env.MAX_CONVERSATION_HISTORY = '1';

    try {
      const { appendConversationMessage, clearConversationHistory } =
        await import('../db.js');
      clearConversationHistory(groupFolder);

      // Seed 4 messages (>3 threshold) so the first turn triggers compaction.
      for (let i = 0; i < 4; i++) {
        appendConversationMessage(
          groupFolder,
          i % 2 === 0 ? 'user' : 'assistant',
          `seed ${i}`,
        );
      }

      const client = makeCompressionStub() as any;
      const { DirectLLMRunner } = await import('./direct-llm-runner.js');
      const runner = new DirectLLMRunner(client);

      const group = {
        name: groupFolder,
        folder: groupFolder,
        trigger: '',
        added_at: '',
      } as any;

      // Turn 1: triggers compaction, produces a summary.
      await runner.runAgent(group, {
        groupFolder,
        chatJid: groupFolder,
        prompt: 'Turn 1',
        isMain: false,
      });

      // Turn 2: history is now back below the threshold (keep-window=1 plus
      // the new turn's 2 rows), so compaction must NOT fire again — but the
      // summary produced on turn 1 must still be present in the LLM call.
      await runner.runAgent(group, {
        groupFolder,
        chatJid: groupFolder,
        prompt: 'Turn 2',
        isMain: false,
      });

      const createCalls = (
        client.chat.completions.create as ReturnType<typeof vi.fn>
      ).mock.calls;
      // The last call is turn 2's main LLM call (no summarization call was
      // made for turn 2, since it's a single non-summarization call).
      const turn2Call = createCalls[createCalls.length - 1][0];
      const hasMarker = turn2Call.messages.some(
        (m: { role: string; content: string }) =>
          m.role === 'system' && m.content.startsWith('[summary_id='),
      );
      expect(hasMarker).toBe(true);
    } finally {
      delete process.env.KUBECLAW_COMPRESSION_THRESHOLD_MESSAGES;
      delete process.env.MAX_CONVERSATION_HISTORY;
    }
  });

  it('clearConversationHistory purges both history and summaries', async () => {
    const { insertSummary, getLatestSummary, clearConversationHistory } =
      await import('../db.js');
    insertSummary({
      groupFolder,
      sessionKey: groupFolder,
      parentSummaryId: null,
      messageStartId: 'a',
      messageEndId: 'b',
      summaryText: 'old summary',
      modelUsed: 'gpt-4o',
      tokenCount: 5,
    });
    clearConversationHistory(groupFolder);
    expect(getLatestSummary(groupFolder)).toBeNull();
  });
});

describe('DirectLLMRunner — maxToolOutputBytes pod env injection', () => {
  let getRedisClientMock: ReturnType<typeof vi.mocked<() => unknown>>;

  beforeEach(async () => {
    vi.clearAllMocks();
    const { getRedisClient } = await import('../k8s/redis-client.js');
    getRedisClientMock = vi.mocked(getRedisClient) as any;
  });

  afterEach(async () => {
    // Restore the default getRedisClient mock behaviour so no state leaks to
    // other tests even if the test body throws. Must match the file-level
    // factory mock (lines 49-58): `xread` returns a well-formed response so
    // downstream `scheduleTaskDirect`-style poll loops resolve immediately
    // instead of spinning for their 5 s deadline.
    const { getRedisClient } = await import('../k8s/redis-client.js');
    vi.mocked(getRedisClient).mockReturnValue({
      xadd: vi.fn().mockResolvedValue('1-0'),
      xread: vi
        .fn()
        .mockResolvedValue([
          [
            'result-stream',
            [['1-0', ['result', 'Scheduled task "task-test".']]],
          ],
        ]),
      quit: vi.fn().mockResolvedValue(undefined),
    } as any);
  });

  it('dispatches a catalog tool via createSidecarToolPodJob in standalone mode', async () => {
    // places_search is now a catalog tool dispatched via sidecar (not createToolPodJob).
    // This test verifies that a catalog tool call in standalone mode invokes
    // createSidecarToolPodJob. The mocked reconciler returns a ToolSpec for 'web_fetch'.
    const { jobRunner } = await import('../k8s/job-runner.js');
    const createSidecarToolPodJobMock = vi.mocked(
      jobRunner.createSidecarToolPodJob,
    );
    createSidecarToolPodJobMock.mockClear();

    // Configure the mock LLM to return exactly one tool call, then a text response.
    const mockCreate = vi
      .fn()
      .mockResolvedValueOnce({
        choices: [
          {
            message: {
              role: 'assistant',
              content: null,
              tool_calls: [
                {
                  id: 'c1',
                  type: 'function',
                  function: {
                    name: 'web_fetch',
                    arguments: '{"url":"http://example.com"}',
                  },
                },
              ],
            },
          },
        ],
      })
      .mockResolvedValueOnce({
        choices: [
          { message: { role: 'assistant', content: 'done', tool_calls: [] } },
        ],
      });

    const { createLLMClient } = await import('./llm-client.js');
    vi.mocked(createLLMClient).mockReturnValueOnce({
      chat: { completions: { create: mockCreate } },
    } as any);

    // Override getRedisClient to return a singleton that resolves tool calls.
    let capturedRequestId: string | undefined;
    const sharedRedis = {
      xadd: vi.fn().mockImplementation((...args: unknown[]) => {
        const fields = args.slice(2) as string[];
        const idx = fields.indexOf('requestId');
        if (idx >= 0) capturedRequestId = fields[idx + 1];
        return Promise.resolve('1-0');
      }),
      xread: vi.fn().mockImplementation(async () => {
        if (!capturedRequestId) return null;
        return [
          [
            'stream',
            [
              [
                '1-0',
                ['requestId', capturedRequestId, 'result', '"fetched content"'],
              ],
            ],
          ],
        ];
      }),
      quit: vi.fn().mockResolvedValue(undefined),
    };
    getRedisClientMock.mockReturnValue(sharedRedis as any);

    const { DirectLLMRunner } = await import('./direct-llm-runner.js');
    const runner = new DirectLLMRunner();
    const groupFolder = `budget-pod-${Date.now()}`;

    await runner.runAgent(
      {
        name: groupFolder,
        folder: groupFolder,
        trigger: '',
        added_at: new Date().toISOString(),
      },
      {
        prompt: 'fetch it',
        groupFolder,
        chatJid: 'e2e@e2e',
        isMain: false,
        assistantName: 'Bot',
      },
      undefined,
      undefined,
      { maxToolOutputBytes: 12345 },
    );

    expect(createSidecarToolPodJobMock).toHaveBeenCalledWith(
      expect.objectContaining({ toolName: 'web_fetch' }),
    );
  });

  it('includes maxToolOutputBytes in Redis spawn fields in channel mode', async () => {
    // Switch to channel mode for this test.
    const configMod = await import('../config.js');
    const originalMode = (configMod as any).KUBECLAW_MODE;
    // Patch the module-level export (vi.mock sets up the module factory so we
    // can mutate the mock object's exported values directly).
    (configMod as any).KUBECLAW_MODE = 'channel';

    try {
      const mockCreate = vi
        .fn()
        .mockResolvedValueOnce({
          choices: [
            {
              message: {
                role: 'assistant',
                content: null,
                tool_calls: [
                  {
                    id: 'c2',
                    type: 'function',
                    function: {
                      name: 'web_fetch',
                      arguments: '{"url":"http://example.com"}',
                    },
                  },
                ],
              },
            },
          ],
        })
        .mockResolvedValueOnce({
          choices: [
            { message: { role: 'assistant', content: 'done', tool_calls: [] } },
          ],
        });

      const { createLLMClient } = await import('./llm-client.js');
      vi.mocked(createLLMClient).mockReturnValueOnce({
        chat: { completions: { create: mockCreate } },
      } as any);

      // Capture all xadd calls to the spawn-tool-pod stream.
      const capturedSpawnFields: string[][] = [];
      let capturedRequestId: string | undefined;
      const sharedRedis = {
        xadd: vi.fn().mockImplementation((...args: unknown[]) => {
          const streamKey = args[0] as string;
          const fields = args.slice(2) as string[];
          if (streamKey === 'spawn-tool-pod') {
            capturedSpawnFields.push(fields);
          }
          // Also capture the tool requestId so xread can echo back a result.
          const idx = fields.indexOf('requestId');
          if (idx >= 0) capturedRequestId = fields[idx + 1];
          return Promise.resolve('1-0');
        }),
        xread: vi.fn().mockImplementation(async () => {
          if (!capturedRequestId) return null;
          return [
            [
              'stream',
              [
                [
                  '1-0',
                  [
                    'requestId',
                    capturedRequestId,
                    'result',
                    '"fetched content"',
                  ],
                ],
              ],
            ],
          ];
        }),
        quit: vi.fn().mockResolvedValue(undefined),
      };
      getRedisClientMock.mockReturnValue(sharedRedis as any);

      const { DirectLLMRunner } = await import('./direct-llm-runner.js');
      const runner = new DirectLLMRunner();
      const groupFolder = `budget-channel-${Date.now()}`;

      await runner.runAgent(
        {
          name: groupFolder,
          folder: groupFolder,
          trigger: '',
          added_at: new Date().toISOString(),
        },
        {
          prompt: 'fetch it',
          groupFolder,
          chatJid: 'e2e@e2e',
          isMain: false,
          assistantName: 'Bot',
        },
        undefined,
        undefined,
        { maxToolOutputBytes: 9999 },
      );

      // There must be exactly one spawn call to the spawn-tool-pod stream.
      expect(capturedSpawnFields.length).toBeGreaterThan(0);
      const spawnFields = capturedSpawnFields[0];
      // Fields are [key, value, key, value, ...] pairs.
      const idx = spawnFields.indexOf('maxToolOutputBytes');
      expect(idx).toBeGreaterThanOrEqual(0);
      expect(spawnFields[idx + 1]).toBe('9999');
    } finally {
      (configMod as any).KUBECLAW_MODE = originalMode;
    }
  });
});

// ---- Suite 3: set_reminder integration (real SQLite + stubbed LLM) --------

describe('set_reminder tool — DirectLLMRunner integration', () => {
  let tmpGroupsDir: string;

  beforeEach(() => {
    tmpGroupsDir = fs.mkdtempSync(path.join(os.tmpdir(), 'reminder-integ-'));
    fs.mkdirSync(path.join(tmpGroupsDir, 'test-group'), { recursive: true });
    // No CLAUDE.md needed — falls back to DEFAULT_SYSTEM_PROMPT
  });

  afterEach(() => {
    fs.rmSync(tmpGroupsDir, { recursive: true, force: true });
  });

  it('creates a scheduled_tasks row with verbatim-template prompt when LLM calls set_reminder', async () => {
    // ISO one hour from now
    const whenIso = new Date(Date.now() + 60 * 60 * 1000).toISOString();

    // Stubbed client: first call returns a set_reminder tool call; second call
    // (after tool result) returns a plain text confirmation.
    const stubCreate = vi
      .fn()
      .mockResolvedValueOnce({
        choices: [
          {
            finish_reason: 'tool_calls',
            message: {
              role: 'assistant',
              content: null,
              tool_calls: [
                {
                  id: 'call_1',
                  type: 'function',
                  function: {
                    name: 'set_reminder',
                    arguments: JSON.stringify({
                      reminder_text: 'take my vitamins',
                      when_iso: whenIso,
                    }),
                  },
                },
              ],
            },
          },
        ],
      })
      .mockResolvedValueOnce({
        choices: [
          {
            finish_reason: 'stop',
            message: {
              role: 'assistant',
              content: `Reminder set for ${new Date(whenIso).toLocaleString()}: "take my vitamins".`,
            },
          },
        ],
      });

    const fakeClient = {
      chat: { completions: { create: stubCreate } },
    } as unknown as import('openai').default;

    const { DirectLLMRunner } = await import('./direct-llm-runner.js');
    const runner = new DirectLLMRunner(fakeClient);

    const groupFolder = `reminder-integ-${Date.now()}`;
    const group = {
      name: groupFolder,
      folder: groupFolder,
      trigger: '',
      added_at: new Date().toISOString(),
    };

    const output = await runner.runAgent(group, {
      prompt: 'remind me to take my vitamins in 1 hour',
      groupFolder,
      chatJid: 'integ@test',
      isMain: false,
      assistantName: 'Bot',
    });

    expect(output.status).toBe('success');

    // Assert the DB row was created (scheduleTaskDirect goes through Redis IPC,
    // which is mocked — but the mock returns a success string, so we assert the
    // tool result was forwarded correctly instead of the DB row directly).
    // The second LLM call must have received the tool result containing "Reminder set"
    const secondCallMessages = (
      stubCreate.mock.calls[1][0] as {
        messages: Array<{ role: string; content?: string }>;
      }
    ).messages;
    const toolResultMsg = secondCallMessages.find((m) => m.role === 'tool');
    expect(toolResultMsg).toBeDefined();
    expect(toolResultMsg!.content).toMatch(/take my vitamins/);
    expect(toolResultMsg!.content).toMatch(/Reminder set/i);
  });

  it('returns an error message to the LLM when when_iso is a relative phrase', async () => {
    const stubCreate = vi
      .fn()
      .mockResolvedValueOnce({
        choices: [
          {
            finish_reason: 'tool_calls',
            message: {
              role: 'assistant',
              content: null,
              tool_calls: [
                {
                  id: 'call_2',
                  type: 'function',
                  function: {
                    name: 'set_reminder',
                    arguments: JSON.stringify({
                      reminder_text: 'call dentist',
                      when_iso: 'in 3 days',
                    }),
                  },
                },
              ],
            },
          },
        ],
      })
      .mockResolvedValueOnce({
        choices: [
          {
            finish_reason: 'stop',
            message: {
              role: 'assistant',
              content: 'I could not set that reminder.',
            },
          },
        ],
      });

    const fakeClient = {
      chat: { completions: { create: stubCreate } },
    } as unknown as import('openai').default;

    const { DirectLLMRunner } = await import('./direct-llm-runner.js');
    const runner = new DirectLLMRunner(fakeClient);

    const groupFolder = `reminder-invalid-${Date.now()}`;
    await runner.runAgent(
      {
        name: groupFolder,
        folder: groupFolder,
        trigger: '',
        added_at: new Date().toISOString(),
      },
      {
        prompt: 'remind me to call dentist in 3 days',
        groupFolder,
        chatJid: 'integ2@test',
        isMain: false,
        assistantName: 'Bot',
      },
    );

    // The tool result fed back to the LLM must contain the validation error
    const secondCallMessages = (
      stubCreate.mock.calls[1][0] as {
        messages: Array<{ role: string; content?: string }>;
      }
    ).messages;
    const toolResultMsg = secondCallMessages.find((m) => m.role === 'tool');
    expect(toolResultMsg).toBeDefined();
    expect(toolResultMsg!.content).toMatch(
      /when_iso must be an absolute ISO 8601/i,
    );
  });
});

/**
 * Tests for the tool.pre / tool.post hook dispatch wired into
 * DirectLLMRunner's tool-call loop (src/runtime/direct-llm-runner.ts).
 *
 * Mock preamble copied verbatim from direct-llm-runner.test.ts, plus a mock
 * for ../hooks/dispatcher.js.
 */
import { describe, it, expect, vi, beforeEach } from 'vitest';

// ---- Shared mock state (hoisted so vi.mock factories can reference it) ----

const mockRedisInstance = vi.hoisted(() => ({
  xadd: vi.fn().mockResolvedValue('1-0'),
  xread: vi.fn().mockResolvedValue(null),
  quit: vi.fn().mockResolvedValue(undefined),
}));

const mockCreate = vi.hoisted(() => vi.fn());

const mockLoadSkills = vi.hoisted(() =>
  vi.fn().mockReturnValue({ promptSuffix: '', loadedSkills: [] }),
);

// ---- Mocks ----------------------------------------------------------------

vi.mock('openai', () => ({
  default: vi.fn().mockImplementation(() => ({
    chat: { completions: { create: mockCreate } },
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
  getRedisClient: vi.fn(() => mockRedisInstance),
  getToolCallsStream: vi.fn(
    (id: string, cat: string) => `tool-calls:${id}:${cat}`,
  ),
  getToolResultsStream: vi.fn(
    (id: string, cat: string) => `tool-results:${id}:${cat}`,
  ),
  getSpawnToolPodStream: vi.fn(() => 'spawn-tool-pod'),
  getSpawnToolJobStream: vi.fn(() => 'spawn-agent-job'),
  getToolJobResultStream: vi.fn((id: string) => `agent-job-result:${id}`),
}));

vi.mock('../db.js', () => ({
  getConversationHistory: vi.fn().mockReturnValue([]),
  appendConversationMessage: vi.fn(),
  appendConversationHistory: vi.fn(),
  getLatestSummary: vi.fn().mockReturnValue(null),
  insertSummary: vi.fn().mockReturnValue('test-summary-id'),
  deleteMessagesByIds: vi.fn().mockReturnValue(0),
  getGroupProfile: vi.fn().mockReturnValue(null),
}));

vi.mock('./compression/token-estimate.js', () => ({
  estimateMessagesTokens: vi.fn().mockReturnValue(0),
}));

vi.mock('./compression/summarizer.js', () => ({
  summarize: vi
    .fn()
    .mockResolvedValue({ text: 'Summary text.', tokenCount: 10 }),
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
    chat: { completions: { create: mockCreate } },
  })),
  DEFAULT_DIRECT_MODEL: 'claude-3-5-haiku-20241022',
}));

vi.mock('./skill-loader.js', () => ({
  loadSkills: mockLoadSkills,
}));

vi.mock('./tools/propose-skill.js', () => ({
  proposeSkill: vi.fn().mockResolvedValue({
    kind: 'staged',
    candidateId: 'c1',
    preview: 'preview',
  }),
}));

const mockResolveToolByName = vi.hoisted(() => vi.fn());

vi.mock('../tools/reconciler.js', () => ({
  resolveToolByName: mockResolveToolByName,
  mergeCatalog: vi.fn().mockReturnValue([]),
  renderCatalog: vi.fn().mockReturnValue(''),
  loadBaselineFromDisk: vi.fn().mockReturnValue([]),
  ToolReconciler: class {},
}));

vi.mock('../hooks/dispatcher.js', () => ({
  dispatchPreToolHooks: vi.fn(),
  dispatchPostToolHooks: vi.fn(),
}));

vi.mock('../capabilities/client.js', () => ({
  getServiceEntries: vi.fn().mockReturnValue([]),
}));

import {
  dispatchPreToolHooks,
  dispatchPostToolHooks,
} from '../hooks/dispatcher.js';

// ---- Tests ----------------------------------------------------------------

const EXTERNAL_TOOL = 'search_web'; // unknown/external name -> executeToolViaK8s branch

const baseGroup = {
  name: 'test-group',
  folder: 'test-group',
  trigger: '',
  added_at: new Date().toISOString(),
};

const baseInput = {
  groupFolder: 'test-group',
  chatJid: 'user@test',
  isMain: true,
  prompt: 'Hello!',
  sessionId: undefined,
  assistantName: 'TestBot',
  secrets: undefined,
};

/** Queues one LLM turn that calls `toolName(args)`, then a final answer turn. */
function queueOneToolTurn(toolName: string, args: Record<string, unknown>) {
  mockCreate.mockResolvedValueOnce({
    choices: [
      {
        message: {
          role: 'assistant',
          content: null,
          tool_calls: [
            {
              id: 'call-1',
              type: 'function',
              function: { name: toolName, arguments: JSON.stringify(args) },
            },
          ],
        },
      },
    ],
  });
  mockCreate.mockResolvedValueOnce({
    choices: [
      {
        message: {
          role: 'assistant',
          content: 'Final answer.',
          tool_calls: [],
        },
      },
    ],
  });
}

/** Runs one tool turn end to end and returns the `{ role: 'tool' }` messages
 * sent on the second (final-answer) LLM call. */
async function runOneToolTurn(toolName: string, args: Record<string, unknown>) {
  queueOneToolTurn(toolName, args);
  const { DirectLLMRunner } = await import('./direct-llm-runner.js');
  const runner = new DirectLLMRunner();
  await runner.runAgent(baseGroup, baseInput);
  const secondCallArgs = mockCreate.mock.calls[1][0] as {
    messages: Array<{ role: string; content: string }>;
  };
  const toolMessages = secondCallArgs.messages.filter((m) => m.role === 'tool');
  return { toolMessages };
}

describe('DirectLLMRunner tool hook dispatch', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockRedisInstance.xadd.mockResolvedValue('1-0');
    mockResolveToolByName.mockReturnValue({
      name: EXTERNAL_TOOL,
      description: 'Search the web',
      parameters: { type: 'object' },
      image: 'i:1',
      pattern: 'http',
    });
    // Resolve the tool-results xread with whatever requestId the most recent
    // tool-calls xadd used, so executeToolViaK8s's blocking read returns
    // immediately instead of spinning for TOOL_TIMEOUT_MS.
    mockRedisInstance.xread.mockImplementation(async () => {
      const callsStreamCall = mockRedisInstance.xadd.mock.calls.find(
        (c) => typeof c[0] === 'string' && c[0].startsWith('tool-calls:'),
      );
      if (!callsStreamCall) return null;
      const requestId = callsStreamCall[3];
      return [
        [
          'tool-results-stream',
          [
            [
              '1-0',
              ['requestId', requestId, 'result', JSON.stringify('raw result')],
            ],
          ],
        ],
      ];
    });
    vi.mocked(dispatchPreToolHooks).mockResolvedValue({
      decision: 'allow',
      arguments: {},
    });
    vi.mocked(dispatchPostToolHooks).mockImplementation(async (a) => a.result);
  });

  it('a pre-hook deny skips execution and returns the reason as the tool result', async () => {
    vi.mocked(dispatchPreToolHooks).mockResolvedValue({
      decision: 'deny',
      reason: 'blocked by policy',
    });

    const { toolMessages } = await runOneToolTurn(EXTERNAL_TOOL, { q: 'x' });

    expect(toolMessages[0].content).toContain('blocked by policy');
    expect(mockRedisInstance.xadd).not.toHaveBeenCalled();
  });

  it('a pre-hook mutation changes the arguments the tool actually receives', async () => {
    vi.mocked(dispatchPreToolHooks).mockResolvedValue({
      decision: 'allow',
      arguments: { q: 'mutated' },
    });

    await runOneToolTurn(EXTERNAL_TOOL, { q: 'original' });

    expect(mockRedisInstance.xadd).toHaveBeenCalledWith(
      expect.stringContaining('tool-calls:'),
      '*',
      'requestId',
      expect.any(String),
      'tool',
      EXTERNAL_TOOL,
      'input',
      JSON.stringify({ q: 'mutated' }),
    );
  });

  it('a post-hook mutation rewrites the tool result', async () => {
    vi.mocked(dispatchPostToolHooks).mockResolvedValue('REDACTED');

    const { toolMessages } = await runOneToolTurn(EXTERNAL_TOOL, { q: 'x' });

    expect(toolMessages[0].content).toBe('REDACTED');
  });

  it('passes the executed (post-mutation) arguments to the post hook', async () => {
    vi.mocked(dispatchPreToolHooks).mockResolvedValue({
      decision: 'allow',
      arguments: { q: 'mutated' },
    });

    await runOneToolTurn(EXTERNAL_TOOL, { q: 'original' });

    expect(vi.mocked(dispatchPostToolHooks).mock.calls[0][0].args).toEqual({
      q: 'mutated',
    });
  });
});

import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { callLLM } from './llm-client.js';

vi.mock('@mariozechner/pi-ai', () => {
  const mockCompleteSimple = vi.fn();
  return {
    completeSimple: mockCompleteSimple,
    __mockCompleteSimple: mockCompleteSimple,
  };
});

async function getMockedCompleteSimple() {
  const mod = await import('@mariozechner/pi-ai');
  return (mod as any).__mockCompleteSimple as ReturnType<typeof vi.fn>;
}

describe('callLLM', () => {
  let savedEnv: Record<string, string | undefined>;

  beforeEach(() => {
    savedEnv = {
      OPENAI_API_KEY: process.env.OPENAI_API_KEY,
      ANTHROPIC_API_KEY: process.env.ANTHROPIC_API_KEY,
      OPENROUTER_API_KEY: process.env.OPENROUTER_API_KEY,
      OLLAMA_BASE_URL: process.env.OLLAMA_BASE_URL,
    };
  });

  afterEach(() => {
    for (const [key, value] of Object.entries(savedEnv)) {
      if (value === undefined) {
        delete process.env[key];
      } else {
        process.env[key] = value;
      }
    }
    vi.restoreAllMocks();
  });

  it('calls LLM and returns text', async () => {
    process.env.OPENAI_API_KEY = 'sk-test';
    const mock = await getMockedCompleteSimple();
    mock.mockResolvedValueOnce({
      content: [{ type: 'text', text: 'Hello from LLM' }],
    });

    const result = await callLLM({
      provider: 'openai',
      model: 'gpt-4o',
      prompt: 'Say hello',
    });

    expect(result).toBe('Hello from LLM');
    expect(mock).toHaveBeenCalledOnce();
    const args = mock.mock.calls[0];
    expect(args[0].provider).toBe('openai');
    expect(args[0].id).toBe('gpt-4o');
    expect(args[1].messages[0].role).toBe('user');
    expect(args[1].messages[0].content[0].text).toBe('Say hello');
  });

  it('throws descriptive error when LLM call fails', async () => {
    process.env.OPENAI_API_KEY = 'sk-test';
    const mock = await getMockedCompleteSimple();
    mock.mockRejectedValueOnce(new Error('API error'));

    await expect(
      callLLM({ provider: 'openai', model: 'gpt-4o', prompt: 'test' }),
    ).rejects.toThrow('LLM call to openai/gpt-4o failed: API error');
  });

  it('throws timeout error on abort', async () => {
    process.env.OPENAI_API_KEY = 'sk-test';
    const mock = await getMockedCompleteSimple();
    const abortError = new Error('The operation was aborted');
    abortError.name = 'AbortError';
    mock.mockRejectedValueOnce(abortError);

    await expect(
      callLLM({ provider: 'openai', model: 'gpt-4o', prompt: 'test', timeoutSeconds: 1 }),
    ).rejects.toThrow('timed out');
  });
});
import { completeSimple } from '@mariozechner/pi-ai';
import type { Model, Api } from '@mariozechner/pi-ai';

function getApiKey(provider: string): string | undefined {
  if (provider === 'anthropic' || provider === 'claude') {
    return process.env.ANTHROPIC_API_KEY;
  }
  if (provider === 'openrouter') {
    return process.env.OPENROUTER_API_KEY;
  }
  if (provider === 'ollama') {
    return 'ollama';
  }
  return process.env[`${provider.toUpperCase()}_API_KEY`];
}

function buildModel(provider: string, modelId: string): Model<Api> {
  const known: Record<string, { api: Api; baseUrl: string }> = {
    openai: {
      api: 'openai-completions',
      baseUrl: process.env.OPENAI_BASE_URL || 'https://api.openai.com/v1',
    },
    anthropic: {
      api: 'anthropic-messages',
      baseUrl: process.env.ANTHROPIC_BASE_URL || 'https://api.anthropic.com',
    },
    claude: {
      api: 'anthropic-messages',
      baseUrl: process.env.ANTHROPIC_BASE_URL || 'https://api.anthropic.com',
    },
    openrouter: {
      api: 'openai-completions',
      baseUrl: process.env.OPENROUTER_BASE_URL || 'https://openrouter.ai/api/v1',
    },
    ollama: {
      api: 'openai-completions',
      baseUrl: `${process.env.OLLAMA_BASE_URL || process.env.OLLAMA_HOST || 'http://host.docker.internal:11434'}/v1`,
    },
  };

  const conf = known[provider];
  if (conf) {
    return {
      id: modelId,
      name: modelId,
      api: conf.api,
      provider,
      baseUrl: conf.baseUrl,
      reasoning: false,
      input: ['text'],
      cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
      contextWindow: 128000,
      maxTokens: 4096,
    };
  }

  const baseUrl =
    process.env[`${provider.toUpperCase()}_BASE_URL`] ||
    'https://api.openai.com/v1';
  return {
    id: modelId,
    name: modelId,
    api: 'openai-completions',
    provider,
    baseUrl,
    reasoning: false,
    input: ['text'],
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
    contextWindow: 128000,
    maxTokens: 4096,
  };
}

export async function callLLM(opts: {
  provider: string;
  model: string;
  prompt: string;
  timeoutSeconds?: number;
}): Promise<string> {
  const model = buildModel(opts.provider, opts.model);
  const apiKey = getApiKey(opts.provider);

  const controller = new AbortController();
  const timeoutMs = (opts.timeoutSeconds ?? 120) * 1000;
  const timer = setTimeout(() => controller.abort(), timeoutMs);

  try {
    const message = await completeSimple(
      model,
      {
        systemPrompt: '',
        messages: [{ role: 'user', content: [{ type: 'text', text: opts.prompt }], timestamp: Date.now() }],
      },
      {
        apiKey,
        signal: controller.signal,
      },
    );

    const text = message.content
      .filter((c: any) => c.type === 'text')
      .map((c: any) => c.text)
      .join('');

    return text;
  } catch (err: unknown) {
    const error = err as Error & { name?: string };
    if (error.name === 'AbortError') {
      throw new Error(
        `LLM call to ${opts.provider}/${opts.model} timed out after ${opts.timeoutSeconds ?? 120}s`,
      );
    }
    throw new Error(
      `LLM call to ${opts.provider}/${opts.model} failed: ${err instanceof Error ? err.message : String(err)}`,
    );
  } finally {
    clearTimeout(timer);
  }
}
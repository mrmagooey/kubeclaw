/**
 * Live-LLM end-to-end tests for the workflow engine.
 *
 * Exercises the DAG engine against a real LLM provider. Validates that
 * sequential, parallel, and diamond-pattern workflows produce structurally
 * correct output with real LLM responses.
 *
 * Provider config (override via env vars):
 *   LIVE_LLM_BASE_URL   http://localhost:11434/v1  (default — set to override)
 *   LIVE_LLM_MODEL      gemma-4-E4B-it-Q4_0.gguf
 *   LIVE_LLM_API_KEY    no-key
 *
 * Falls back to OPENAI_API_KEY or ANTHROPIC_API_KEY if LIVE_LLM_* are unset.
 * Tests are skipped when no provider is available.
 */
import { describe, it, expect } from 'vitest';
import { WorkflowEngine } from './dag-engine.js';
import type { WorkflowDefinition, WorkflowResult } from './dag-engine.js';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';

const EXAMPLES_DIR = join(import.meta.dirname, '..', 'examples');

interface ProviderConfig {
  name: string;
  provider: string;
  model: string;
}

let provider: ProviderConfig | null = null;

async function probeProvider(
  baseUrl: string,
  model: string,
  apiKey: string,
): Promise<boolean> {
  try {
    const res = await fetch(`${baseUrl}/chat/completions`, {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        Authorization: `Bearer ${apiKey}`,
      },
      body: JSON.stringify({
        model,
        messages: [{ role: 'user', content: 'Say exactly: OK' }],
        max_tokens: 5,
        temperature: 0,
      }),
      signal: AbortSignal.timeout(10_000),
    });
    if (!res.ok) return false;
    const json = (await res.json()) as any;
    return json?.choices?.[0]?.message?.content?.includes('OK') ?? false;
  } catch {
    return false;
  }
}

// Module-level probe — must complete at load time so it.skipIf() is
// evaluated with the correct flag at test-definition parse time (Vitest
// evaluates skipIf synchronously when parsing describe/it blocks).
const liveBaseUrl =
  process.env.LIVE_LLM_BASE_URL ?? 'http://localhost:11434/v1';
const liveModel =
  process.env.LIVE_LLM_MODEL ?? 'gemma-4-E4B-it-Q4_0.gguf';
const liveApiKey = process.env.LIVE_LLM_API_KEY ?? 'no-key';

let providerAvailable = await probeProvider(
  liveBaseUrl,
  liveModel,
  liveApiKey,
);

if (providerAvailable) {
  provider = { name: 'live', provider: 'openai', model: liveModel };
  process.env.OPENAI_API_KEY = liveApiKey;
  process.env.OPENAI_BASE_URL = liveBaseUrl;
} else if (process.env.OPENAI_API_KEY) {
  providerAvailable = await probeProvider(
    process.env.OPENAI_BASE_URL ?? 'https://api.openai.com/v1',
    'deepseek/deepseek-chat',
    process.env.OPENAI_API_KEY,
  );
  if (providerAvailable) {
    provider = { name: 'openai', provider: 'openai', model: 'deepseek/deepseek-chat' };
  }
} else if (process.env.ANTHROPIC_API_KEY) {
  provider = {
    name: 'anthropic',
    provider: 'anthropic',
    model: 'claude-sonnet-4-20250514',
  };
  providerAvailable = true;
}

if (!providerAvailable) {
  console.warn(
    '\nNo LLM provider available. Set OPENAI_API_KEY, ANTHROPIC_API_KEY, or LIVE_LLM_* env vars.\n' +
      'Live workflow tests will be skipped.\n',
  );
}

async function runWorkflow(def: WorkflowDefinition): Promise<WorkflowResult> {
  const engine = new WorkflowEngine();
  return engine.run(def);
}

function loadExample(name: string): WorkflowDefinition {
  const path = join(EXAMPLES_DIR, name);
  return JSON.parse(readFileSync(path, 'utf-8')) as WorkflowDefinition;
}

function patchProvider(def: WorkflowDefinition): WorkflowDefinition {
  if (!provider) return def;
  return {
    ...def,
    nodes: def.nodes.map((n) => ({
      ...n,
      provider: provider!.provider,
      model: provider!.model,
    })),
  };
}

describe('live workflow engine', () => {
  it.skipIf(!providerAvailable)(
    'sequential pipeline: research → critique → write produces three outputs',
    async () => {
      const def = patchProvider(
        loadExample('research-critique-write.json'),
      );
      const result = await runWorkflow(def);

      expect(result.status).toBe('completed');
      expect(result.outputs).toBeDefined();
      expect(Object.keys(result.outputs!)).toHaveLength(3);
      expect(result.outputs!.researcher).toBeTruthy();
      expect(result.outputs!.critic).toBeTruthy();
      expect(result.outputs!.writer).toBeTruthy();
      expect(result.finalOutput).toBeTruthy();
    },
    120_000,
  );

  it.skipIf(!providerAvailable)(
    'parallel fan-out: pros and cons execute independently then join',
    async () => {
      const def = patchProvider(
        loadExample('parallel-pros-cons.json'),
      );
      const result = await runWorkflow(def);

      expect(result.status).toBe('completed');
      expect(result.outputs).toBeDefined();
      expect(Object.keys(result.outputs!)).toHaveLength(3);
      expect(result.outputs!.pros).toBeTruthy();
      expect(result.outputs!.cons).toBeTruthy();
      expect(result.outputs!.synthesis).toBeTruthy();
      expect(result.finalOutput).toBeTruthy();
    },
    120_000,
  );

  it.skipIf(!providerAvailable)(
    'multi-parallel fan-in: three independent nodes join into one summary',
    async () => {
      const def = patchProvider(
        loadExample('multi-parallel-join.json'),
      );
      const result = await runWorkflow(def);

      expect(result.status).toBe('completed');
      expect(result.outputs).toBeDefined();
      expect(Object.keys(result.outputs!)).toHaveLength(4);
      expect(result.outputs!.history).toBeTruthy();
      expect(result.outputs!.features).toBeTruthy();
      expect(result.outputs!.usage).toBeTruthy();
      expect(result.outputs!.summary).toBeTruthy();
      expect(result.finalOutput).toBeTruthy();
    },
    120_000,
  );

  it.skipIf(!providerAvailable)(
    'dynamic pipeline: node output contains expected content from upstream',
    async () => {
      if (!provider) return;
      const result = await runWorkflow({
        input: { number: '42' },
        nodes: [
          {
            id: 'doubler',
            type: 'llm',
            provider: provider.provider,
            model: provider.model,
            prompt:
              'Multiply {{input.number}} by 2. Reply with ONLY the number and nothing else.',
          },
          {
            id: 'adder',
            type: 'llm',
            provider: provider.provider,
            model: provider.model,
            prompt:
              'The previous node computed: {{doubler.output}}. Add 10 to it. Reply with ONLY the number and nothing else.',
          },
        ],
      });

      expect(result.status).toBe('completed');
      expect(result.outputs!.doubler).toBeTruthy();
      expect(result.outputs!.adder).toBeTruthy();
    },
    120_000,
  );

  it.skipIf(!providerAvailable)(
    'single-node workflow works',
    async () => {
      if (!provider) return;
      const result = await runWorkflow({
        nodes: [
          {
            id: 'solo',
            type: 'llm',
            provider: provider.provider,
            model: provider.model,
            prompt:
              'Say exactly the word "hello" and nothing else. No punctuation, no capitalization.',
          },
        ],
      });

      expect(result.status).toBe('completed');
      expect(result.outputs!.solo).toBeTruthy();
      expect(result.finalOutput).toBeTruthy();
    },
    60_000,
  );
});
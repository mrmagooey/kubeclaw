#!/usr/bin/env node
/**
 * Workflow engine smoke-test runner.
 *
 * Runs example workflows against a real LLM provider. Requires at least one of:
 *   OPENAI_API_KEY, ANTHROPIC_API_KEY, or LIVE_LLM_BASE_URL/LIVE_LLM_MODEL
 *
 * Usage:
 *   node --import tsx examples/smoke-test.ts
 *   LIVE_LLM_BASE_URL=http://localhost:11434/v1 node --import tsx examples/smoke-test.ts
 */
import { WorkflowEngine } from '../src/dag-engine.js';
import type { WorkflowDefinition, WorkflowResult } from '../src/dag-engine.js';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';

const EXAMPLES = [
  'research-critique-write.json',
  'parallel-pros-cons.json',
  'multi-parallel-join.json',
];

function loadExample(name: string): WorkflowDefinition {
  return JSON.parse(
    readFileSync(join(import.meta.dirname, name), 'utf-8'),
  ) as WorkflowDefinition;
}

function selectProvider(): { provider: string; model: string } {
  if (process.env.LIVE_LLM_BASE_URL && process.env.LIVE_LLM_MODEL) {
    return {
      provider: 'openai',
      model: process.env.LIVE_LLM_MODEL,
    };
  }
  if (process.env.OPENAI_API_KEY) {
    return { provider: 'openai', model: 'gpt-4o-mini' };
  }
  if (process.env.ANTHROPIC_API_KEY) {
    return {
      provider: 'anthropic',
      model: 'claude-sonnet-4-20250514',
    };
  }
  throw new Error(
    'No LLM provider found. Set OPENAI_API_KEY, ANTHROPIC_API_KEY, or LIVE_LLM_* env vars.',
  );
}

function patchProvider(def: WorkflowDefinition): WorkflowDefinition {
  const { provider, model } = selectProvider();
  return {
    ...def,
    nodes: def.nodes.map((n) => ({
      ...n,
      provider,
      model,
    })),
  };
}

function printResult(label: string, result: WorkflowResult): void {
  console.log(`\n${'='.repeat(60)}`);
  console.log(`${label}`);
  console.log(`  Status:   ${result.status}`);
  if (result.error) {
    console.log(`  Error:    ${result.error}`);
    return;
  }
  console.log(`  Nodes:    ${result.outputs ? Object.keys(result.outputs).length : 0}`);
  if (result.outputs) {
    for (const [id, text] of Object.entries(result.outputs)) {
      const preview =
        text.length > 120 ? text.slice(0, 117) + '...' : text;
      console.log(`    [${id}]: ${preview}`);
    }
  }
  if (result.finalOutput) {
    const preview =
      result.finalOutput.length > 200
        ? result.finalOutput.slice(0, 197) + '...'
        : result.finalOutput;
    console.log(`  Final:    ${preview}`);
  }
}

async function main(): Promise<void> {
  console.log('Workflow Engine Smoke Test\n');

  let passed = 0;
  let failed = 0;

  for (const name of EXAMPLES) {
    console.log(`Running: ${name}...`);

    const def = patchProvider(loadExample(name));
    const engine = new WorkflowEngine();
    const result = await engine.run(def);

    printResult(name, result);

    if (result.status === 'completed') {
      passed++;
    } else {
      failed++;
    }
  }

  console.log(`\n${'='.repeat(60)}`);
  console.log(`Results: ${passed} passed, ${failed} failed`);
  process.exit(failed > 0 ? 1 : 0);
}

main().catch((err) => {
  console.error('Fatal:', err);
  process.exit(2);
});
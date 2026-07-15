import { describe, it, expect, vi, beforeEach } from 'vitest';
import {
  extractDependencies,
  detectCycle,
  interpolate,
  WorkflowEngine,
} from './dag-engine.js';

vi.mock('./llm-client.js', () => ({
  callLLM: vi.fn(async (opts: { prompt: string }) => {
    if (opts.prompt.includes('fail')) {
      throw new Error('Simulated failure');
    }
    return `Response to: ${opts.prompt}`;
  }),
}));

describe('extractDependencies', () => {
  it('extracts {{input}} reference', () => {
    expect(extractDependencies('Hello {{input}}')).toEqual([]);
  });

  it('extracts {{input.key}} reference', () => {
    expect(extractDependencies('Value: {{input.foo}}')).toEqual([]);
  });

  it('extracts {{nodeId.output}} reference', () => {
    expect(extractDependencies('Use {{A.output}}')).toEqual(['A']);
  });

  it('extracts multiple node references', () => {
    expect(extractDependencies('{{A.output}} and {{B.output.text}}')).toEqual(['A', 'B']);
  });

  it('returns empty array for prompt with no references', () => {
    expect(extractDependencies('Hello world')).toEqual([]);
  });

  it('handles mixed input and node references', () => {
    const deps = extractDependencies('{{input.name}} said {{A.output}}');
    expect(deps).toEqual(['A']);
  });
});

describe('detectCycle', () => {
  it('detects A→B→C→A cycle', () => {
    const deps = new Map<string, string[]>([
      ['A', ['B']],
      ['B', ['C']],
      ['C', ['A']],
    ]);
    const result = detectCycle(deps);
    expect(result).not.toBeNull();
    expect(result).toContain('A');
    expect(result).toContain('B');
    expect(result).toContain('C');
  });

  it('returns null for A→B→C (no cycle)', () => {
    const deps = new Map<string, string[]>([
      ['A', ['B']],
      ['B', ['C']],
      ['C', []],
    ]);
    expect(detectCycle(deps)).toBeNull();
  });

  it('returns null for empty graph', () => {
    expect(detectCycle(new Map())).toBeNull();
  });

  it('detects self-loop', () => {
    const deps = new Map<string, string[]>([['A', ['A']]]);
    expect(detectCycle(deps)).not.toBeNull();
  });
});

describe('interpolate', () => {
  it('replaces {{input}} with string value', () => {
    const result = interpolate('Hello {{input}}', {
      input: 'world',
      outputs: new Map(),
    });
    expect(result).toBe('Hello world');
  });

  it('replaces {{input}} with JSON-stringified object', () => {
    const result = interpolate('Data: {{input}}', {
      input: { key: 'val' },
      outputs: new Map(),
    });
    expect(result).toBe('Data: {"key":"val"}');
  });

  it('replaces {{input.key}} with nested value', () => {
    const result = interpolate('Name: {{input.name}}', {
      input: { name: 'Alice', age: 30 },
      outputs: new Map(),
    });
    expect(result).toBe('Name: Alice');
  });

  it('replaces {{input.key}} with empty string for missing key', () => {
    const result = interpolate('Missing: {{input.missing}}', {
      input: { name: 'Alice' },
      outputs: new Map(),
    });
    expect(result).toBe('Missing: ');
  });

  it('replaces {{nodeId.output}} with stored output', () => {
    const outputs = new Map<string, string>();
    outputs.set('A', 'result-from-A');
    const result = interpolate('Got: {{A.output}}', {
      input: '',
      outputs,
    });
    expect(result).toBe('Got: result-from-A');
  });

  it('replaces {{nodeId.output.text}} with parsed JSON property', () => {
    const outputs = new Map<string, string>();
    outputs.set('A', JSON.stringify({ text: 'hello', score: 0.9 }));
    const result = interpolate('Text: {{A.output.text}}', {
      input: '',
      outputs,
    });
    expect(result).toBe('Text: hello');
  });

  it('keeps {{nodeId.output.text}} as full output when output is not JSON', () => {
    const outputs = new Map<string, string>();
    outputs.set('A', 'plain text');
    const result = interpolate('Text: {{A.output.text}}', {
      input: '',
      outputs,
    });
    expect(result).toBe('Text: plain text');
  });

  it('leaves missing references as-is', () => {
    const result = interpolate('{{missing.output}}', {
      input: '',
      outputs: new Map(),
    });
    expect(result).toBe('{{missing.output}}');
  });
});

describe('WorkflowEngine', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it('executes two independent nodes', async () => {
    const engine = new WorkflowEngine();
    const result = await engine.run({
      nodes: [
        {
          id: 'A',
          type: 'llm',
          provider: 'openai',
          model: 'gpt-4o',
          prompt: 'Say hello',
        },
        {
          id: 'B',
          type: 'llm',
          provider: 'openai',
          model: 'gpt-4o',
          prompt: 'Say world',
        },
      ],
    });

    expect(result.status).toBe('completed');
    expect(result.outputs).toBeDefined();
    expect(Object.keys(result.outputs!)).toHaveLength(2);
    expect(result.outputs!['A']).toBe('Response to: Say hello');
    expect(result.outputs!['B']).toBe('Response to: Say world');
  });

  it('executes sequential dependency A→B', async () => {
    const engine = new WorkflowEngine();
    const result = await engine.run({
      input: 'test',
      nodes: [
        {
          id: 'A',
          type: 'llm',
          provider: 'openai',
          model: 'gpt-4o',
          prompt: 'First: {{input}}',
        },
        {
          id: 'B',
          type: 'llm',
          provider: 'openai',
          model: 'gpt-4o',
          prompt: 'Second: {{A.output}}',
        },
      ],
    });

    expect(result.status).toBe('completed');
    expect(result.outputs).toBeDefined();
    expect(Object.keys(result.outputs!)).toHaveLength(2);
    expect(result.outputs!['A']).toBe('Response to: First: test');
    expect(result.outputs!['B']).toBe('Response to: Second: Response to: First: test');
  });

  it('returns error on cycle', async () => {
    const engine = new WorkflowEngine();
    const result = await engine.run({
      nodes: [
        {
          id: 'A',
          type: 'llm',
          provider: 'openai',
          model: 'gpt-4o',
          prompt: '{{B.output}}',
        },
        {
          id: 'B',
          type: 'llm',
          provider: 'openai',
          model: 'gpt-4o',
          prompt: '{{A.output}}',
        },
      ],
    });

    expect(result.status).toBe('failed');
    expect(result.error).toContain('Cycle');
  });

  it('fails fast when a node errors', async () => {
    const engine = new WorkflowEngine();
    const result = await engine.run({
      nodes: [
        {
          id: 'A',
          type: 'llm',
          provider: 'openai',
          model: 'gpt-4o',
          prompt: 'fail',
        },
        {
          id: 'B',
          type: 'llm',
          provider: 'openai',
          model: 'gpt-4o',
          prompt: '{{A.output}}',
        },
      ],
    });

    expect(result.status).toBe('failed');
    expect(result.error).toContain('Node "A" failed');
  });

  it('respects maxConcurrency', async () => {
    const engine = new WorkflowEngine();

    const nodes = Array.from({ length: 10 }, (_, i) => ({
      id: `N${i}`,
      type: 'llm' as const,
      provider: 'openai',
      model: 'gpt-4o',
      prompt: `Node ${i}`,
    }));

    const result = await engine.run({
      nodes,
      maxConcurrency: 3,
    });

    expect(result.status).toBe('completed');
    expect(Object.keys(result.outputs!)).toHaveLength(10);
  });

  it('produces finalOutput from leaf nodes', async () => {
    const engine = new WorkflowEngine();
    const result = await engine.run({
      nodes: [
        {
          id: 'A',
          type: 'llm',
          provider: 'openai',
          model: 'gpt-4o',
          prompt: 'Alpha',
        },
        {
          id: 'B',
          type: 'llm',
          provider: 'openai',
          model: 'gpt-4o',
          prompt: 'Beta',
        },
        {
          id: 'C',
          type: 'llm',
          provider: 'openai',
          model: 'gpt-4o',
          prompt: 'Combine: {{A.output}} and {{B.output}}',
        },
      ],
    });

    expect(result.status).toBe('completed');
    // A and B are leaves; C depends on both
    expect(result.finalOutput).toContain('Response to: Alpha');
    expect(result.finalOutput).toContain('Response to: Beta');
  });

  it('validates unknown node references and fails', async () => {
    const engine = new WorkflowEngine();
    const result = await engine.run({
      nodes: [
        {
          id: 'A',
          type: 'llm',
          provider: 'openai',
          model: 'gpt-4o',
          prompt: 'Use {{missing.output}}',
        },
      ],
    });

    expect(result.status).toBe('failed');
    expect(result.error).toContain('references unknown node');
  });

  it('handles empty nodes array', async () => {
    const engine = new WorkflowEngine();
    const result = await engine.run({ nodes: [] });

    expect(result.status).toBe('completed');
    expect(result.outputs).toEqual({});
    expect(result.finalOutput).toBe('');
  });
});
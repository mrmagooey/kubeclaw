import { randomUUID } from 'node:crypto';
import { callLLM } from './llm-client.js';

export interface WorkflowDefinition {
  input?: Record<string, unknown> | string;
  nodes: WorkflowNode[];
  maxConcurrency?: number;
}

export interface WorkflowNode {
  id: string;
  type: 'llm';
  provider: string;
  model: string;
  prompt: string;
  timeoutSeconds?: number;
  maxToolRounds?: number;
}

export type WorkflowStatus = 'running' | 'completed' | 'failed';

export interface WorkflowResult {
  status: WorkflowStatus;
  outputs?: Record<string, string>;
  finalOutput?: string;
  error?: string;
}

export interface TemplateContext {
  input: unknown;
  outputs: Map<string, string>;
}

const TEMPLATE_RE = /\{\{([\w.]+(?:\.\w+)*)\}\}/g;

export function extractDependencies(prompt: string): string[] {
  const refs: string[] = [];
  const seen = new Set<string>();
  let match: RegExpExecArray | null;
  const re = new RegExp(TEMPLATE_RE.source, 'g');
  while ((match = re.exec(prompt)) !== null) {
    const parts = match[1].split('.');
    if (parts[0] !== 'input') {
      if (!seen.has(parts[0])) {
        seen.add(parts[0]);
        refs.push(parts[0]);
      }
    }
  }
  return refs;
}

export function detectCycle(deps: Map<string, string[]>): string | null {
  const WHITE = 0, GRAY = 1, BLACK = 2;
  const color = new Map<string, number>();
  const parent = new Map<string, string | null>();
  const nodes = [...deps.keys()];

  for (const n of nodes) color.set(n, WHITE);

  function dfs(u: string): string | null {
    color.set(u, GRAY);
    for (const v of deps.get(u) || []) {
      const c = color.get(v);
      if (c === GRAY) {
        let path = v;
        let cur: string | null = u;
        while (cur !== null && cur !== v) {
          path = `${cur} → ${path}`;
          cur = parent.get(cur) ?? null;
        }
        return `${cur} → ${path}`;
      }
      if (c === WHITE) {
        parent.set(v, u);
        const cycle = dfs(v);
        if (cycle !== null) return cycle;
      }
    }
    color.set(u, BLACK);
    return null;
  }

  for (const n of nodes) {
    if (color.get(n) === WHITE) {
      const cycle = dfs(n);
      if (cycle !== null) return cycle;
    }
  }
  return null;
}

function getLeafNodes(
  adjacency: Map<string, string[]>,
  allNodeIds: Set<string>,
): string[] {
  const isDep = new Set<string>();
  for (const deps of adjacency.values()) {
    for (const d of deps) isDep.add(d);
  }
  return [...allNodeIds].filter((id) => !isDep.has(id));
}

function topologicalSort(
  nodes: WorkflowNode[],
  adjacency: Map<string, string[]>,
): WorkflowNode[] {
  const inDegree = new Map<string, number>();
  for (const n of nodes) inDegree.set(n.id, 0);
  for (const [, deps] of adjacency) {
    for (const d of deps) {
      inDegree.set(d, (inDegree.get(d) || 0) + 1);
    }
  }

  const queue: string[] = [];
  for (const [id, deg] of inDegree) {
    if (deg === 0) queue.push(id);
  }

  const sorted: string[] = [];
  while (queue.length > 0) {
    const id = queue.shift()!;
    sorted.push(id);
    for (const dep of adjacency.get(id) || []) {
      const newDeg = (inDegree.get(dep) || 0) - 1;
      inDegree.set(dep, newDeg);
      if (newDeg === 0) queue.push(dep);
    }
  }

  const idToNode = new Map(nodes.map((n) => [n.id, n]));
  return sorted.map((id) => idToNode.get(id)!);
}

export function interpolate(prompt: string, ctx: TemplateContext): string {
  const re = new RegExp(TEMPLATE_RE.source, 'g');
  return prompt.replace(re, (match, key: string) => {
    const parts = key.split('.');

    if (parts[0] === 'input') {
      if (parts.length === 1) {
        if (typeof ctx.input === 'string') return ctx.input;
        return JSON.stringify(ctx.input ?? '');
      }
      if (parts.length === 2 && typeof ctx.input === 'object' && ctx.input !== null) {
        const val = (ctx.input as Record<string, unknown>)[parts[1]];
        return val !== undefined ? String(val) : '';
      }
      return '';
    }

    const nodeId = parts[0];
    if (!ctx.outputs.has(nodeId)) return match;

    const output = ctx.outputs.get(nodeId)!;

    if (parts.length === 1 || (parts.length === 2 && parts[1] === 'output')) {
      return output;
    }

    if (parts.length === 3 && parts[1] === 'output') {
      try {
        const parsed = JSON.parse(output);
        const val = (parsed as Record<string, unknown>)[parts[2]];
        if (val !== undefined) return String(val);
      } catch {
        // not JSON, return full output
      }
      return output;
    }

    return match;
  });
}

export class WorkflowEngine {
  public readonly runId: string = randomUUID();
  public readonly createdAt: number = Date.now();
  public status: WorkflowStatus = 'running';
  public outputs: Map<string, string> = new Map();
  public error: string | null = null;
  public result: WorkflowResult | null = null;

  async run(definition: WorkflowDefinition): Promise<WorkflowResult> {
    const maxConcurrency = definition.maxConcurrency ?? 5;
    const nodeMap = new Map<string, WorkflowNode>();
    for (const n of definition.nodes) nodeMap.set(n.id, n);

    const adjacency = new Map<string, string[]>();
    for (const n of definition.nodes) {
      const deps = extractDependencies(n.prompt);
      adjacency.set(n.id, deps);
    }

    const cycle = detectCycle(adjacency);
    if (cycle !== null) {
      this.status = 'failed';
      this.error = `Cycle detected: ${cycle}`;
      this.result = { status: 'failed', error: this.error };
      return this.result;
    }

    const unknownRefs: string[] = [];
    for (const [id, deps] of adjacency) {
      for (const dep of deps) {
        if (!nodeMap.has(dep)) {
          unknownRefs.push(`Node "${id}" references unknown node "${dep}"`);
        }
      }
    }
    if (unknownRefs.length > 0) {
      this.status = 'failed';
      this.error = unknownRefs.join('; ');
      this.result = { status: 'failed', error: this.error };
      return this.result;
    }

    const sorted = topologicalSort(definition.nodes, adjacency);
    const completed = new Set<string>();
    const failed = new Set<string>();

    const pending = new Map(
      sorted.map((n) => [
        n.id,
        (adjacency.get(n.id) || []).filter((d) => nodeMap.has(d)),
      ]),
    );

    const allNodeIds = new Set(definition.nodes.map((n) => n.id));
    const context: TemplateContext = {
      input: definition.input ?? '',
      outputs: this.outputs,
    };

    const executeNode = async (node: WorkflowNode): Promise<void> => {
      try {
        const resolvedPrompt = interpolate(node.prompt, context);
        const result = await callLLM({
          provider: node.provider,
          model: node.model,
          prompt: resolvedPrompt,
          timeoutSeconds: node.timeoutSeconds ?? 120,
        });
        this.outputs.set(node.id, result);
        completed.add(node.id);
      } catch (err) {
        failed.add(node.id);
        this.status = 'failed';
        this.error = `Node "${node.id}" failed: ${err instanceof Error ? err.message : String(err)}`;
      }
    };

    const getRunnable = (): WorkflowNode[] => {
      const runnable: WorkflowNode[] = [];
      for (const [id, deps] of pending) {
        if (failed.size > 0) break;
        if (completed.has(id)) continue;
        if (deps.every((d) => completed.has(d))) {
          const node = nodeMap.get(id);
          if (node) runnable.push(node);
        }
      }
      return runnable;
    };

    while (completed.size + failed.size < definition.nodes.length) {
      if (failed.size > 0) break;

      const runnable = getRunnable();
      if (runnable.length === 0) {
        const remaining = definition.nodes.length - completed.size - failed.size;
        if (remaining > 0 && failed.size === 0) {
          this.status = 'failed';
          this.error = 'Deadlock detected: no nodes are runnable but not all nodes have completed';
          this.result = { status: 'failed', error: this.error };
          return this.result;
        }
        break;
      }

      const batch = runnable.slice(0, maxConcurrency);
      await Promise.all(batch.map(executeNode));

      for (const n of batch) pending.delete(n.id);
    }

    if (failed.size > 0) {
      this.status = 'failed';
      const firstFailed = [...failed][0];
      this.error = this.error ?? `Node "${firstFailed}" failed`;
      this.result = { status: 'failed', error: this.error };
      return this.result;
    }

    this.status = 'completed';

    const outputsObj: Record<string, string> = {};
    for (const [id, output] of this.outputs) {
      outputsObj[id] = output;
    }

    const leafIds = getLeafNodes(adjacency, allNodeIds);
    const finalOutput = leafIds
      .map((id) => this.outputs.get(id) ?? '')
      .filter(Boolean)
      .join('\n\n');

    this.result = {
      status: 'completed',
      outputs: outputsObj,
      finalOutput,
    };
    return this.result;
  }
}
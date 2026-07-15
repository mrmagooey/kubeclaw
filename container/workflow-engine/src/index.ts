import express from 'express';
import { McpServer } from '@modelcontextprotocol/sdk/server/mcp.js';
import { StreamableHTTPServerTransport } from '@modelcontextprotocol/sdk/server/streamableHttp.js';
import { z } from 'zod';
import { WorkflowEngine } from './dag-engine.js';
import type { WorkflowDefinition, WorkflowResult } from './dag-engine.js';

const RUN_TTL_MS = 300_000;
const CLEANUP_INTERVAL_MS = 60_000;

const activeRuns = new Map<string, WorkflowEngine>();

function cleanupStaleRuns(): void {
  const now = Date.now();
  for (const [id, engine] of activeRuns) {
    if (engine.status !== 'running' && now - engine.createdAt > RUN_TTL_MS) {
      activeRuns.delete(id);
    }
  }
}

function createMcpServer(): McpServer {
  const server = new McpServer(
    { name: 'kubeclaw-workflow-engine', version: '1.0.0' },
    { capabilities: { tools: {} } },
  );

  server.tool(
    'execute_workflow',
    'Execute a DAG workflow definition',
    {
      definition: z.object({
        input: z.object({}).passthrough().optional().describe('Input context'),
        nodes: z
          .array(z.object({}).passthrough())
          .describe('Array of workflow nodes'),
        maxConcurrency: z
          .number()
          .optional()
          .describe('Max parallel nodes (default 5)'),
      }),
    },
    async (args) => {
      const engine = new WorkflowEngine();
      activeRuns.set(engine.runId, engine);

      engine.run(args.definition as unknown as WorkflowDefinition).catch((err) => {
        // Any rejection that escapes run() (e.g. a malformed node shape that
        // throws before the engine sets its own failed state) must still mark
        // the run observable so get_workflow_result does not hang on
        // status='running' forever, and so cleanupStaleRuns can reap it.
        const message = err instanceof Error ? err.message : String(err);
        console.error(`Workflow run ${engine.runId} failed:`, message);
        engine.status = 'failed';
        engine.error = message;
        engine.result = { status: 'failed', error: message };
      });

      return {
        content: [
          { type: 'text' as const, text: JSON.stringify({ runId: engine.runId }) },
        ],
      };
    },
  );

  server.tool(
    'get_workflow_result',
    'Get the result of a previously executed workflow',
    {
      runId: z.string().describe('Workflow run ID'),
    },
    async (args) => {
      const engine = activeRuns.get(args.runId);

      if (!engine) {
        return {
          content: [
            {
              type: 'text' as const,
              text: JSON.stringify({ status: 'failed', error: 'Run not found' }),
            },
          ],
        };
      }

      if (engine.status === 'running') {
        return {
          content: [
            { type: 'text' as const, text: JSON.stringify({ status: 'running' }) },
          ],
        };
      }

      activeRuns.delete(args.runId);

      const result: WorkflowResult = {
        status: engine.status,
      };

      if (engine.status === 'completed' && engine.result) {
        result.outputs = engine.result.outputs;
        result.finalOutput = engine.result.finalOutput;
      }

      if (engine.error) {
        result.error = engine.error;
      }

      return {
        content: [
          { type: 'text' as const, text: JSON.stringify(result) },
        ],
      };
    },
  );

  return server;
}

async function main(): Promise<void> {
  const app = express();
  app.use(express.json());

  app.get('/health', (_req, res) => {
    res.json({ status: 'ok' });
  });

  app.all('/mcp', async (req, res) => {
    const transport = new StreamableHTTPServerTransport({
      sessionIdGenerator: () => crypto.randomUUID(),
    });
    const server = createMcpServer();
    await server.server.connect(transport);
    try {
      await transport.handleRequest(req, res, req.body);
    } finally {
      await server.server.close();
    }
  });

  setInterval(cleanupStaleRuns, CLEANUP_INTERVAL_MS);

  const port = parseInt(process.env.PORT || '3000', 10);
  app.listen(port, () => {
    console.error(`Workflow engine listening on port ${port}`);
  });
}

main().catch((err) => {
  console.error('Fatal error:', err);
  process.exit(1);
});
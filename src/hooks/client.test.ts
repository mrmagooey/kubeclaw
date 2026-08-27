import { describe, it, expect, afterEach } from 'vitest';
import { createServer, type Server } from 'node:http';
import { callHook } from './client.js';
import type { HookRequest } from './types.js';

let server: Server | undefined;

async function serve(
  handler: (body: string) => {
    status?: number;
    body: string;
    delayMs?: number;
  },
): Promise<string> {
  server = createServer((req, res) => {
    let raw = '';
    req.on('data', (c) => (raw += c));
    req.on('end', () => {
      const { status = 200, body, delayMs = 0 } = handler(raw);
      setTimeout(() => {
        res.writeHead(status, { 'content-type': 'application/json' });
        res.end(body);
      }, delayMs);
    });
  });
  await new Promise<void>((r) => server!.listen(0, '127.0.0.1', r));
  const { port } = server!.address() as { port: number };
  return `http://127.0.0.1:${port}`;
}

afterEach(() => server?.close());

const req: HookRequest = {
  version: 1,
  point: 'tool.pre',
  group: 'g',
  channel: 'http',
  tool: { name: 'search_web', arguments: { q: 'x' } },
};

describe('callHook', () => {
  it('POSTs the envelope and returns the parsed decision', async () => {
    let seen = '';
    const endpoint = await serve((body) => {
      seen = body;
      return { body: JSON.stringify({ decision: 'deny', reason: 'nope' }) };
    });
    const out = await callHook(
      { name: 'guard', endpoint, path: '/hook', timeoutMs: 1000 },
      req,
      10_000,
    );
    expect(out).toEqual({ decision: 'deny', reason: 'nope' });
    expect(JSON.parse(seen)).toEqual(req);
  });

  it('returns an error on a non-2xx response', async () => {
    const endpoint = await serve(() => ({ status: 500, body: 'boom' }));
    const out = await callHook(
      { name: 'guard', endpoint, path: '/hook', timeoutMs: 1000 },
      req,
      10_000,
    );
    expect(out).toMatchObject({ error: expect.stringContaining('500') });
  });

  it('returns an error when the hook exceeds its timeout', async () => {
    const endpoint = await serve(() => ({
      body: JSON.stringify({ decision: 'allow' }),
      delayMs: 300,
    }));
    const out = await callHook(
      { name: 'guard', endpoint, path: '/hook', timeoutMs: 50 },
      req,
      10_000,
    );
    expect(out).toHaveProperty('error');
  });

  it('clamps the timeout to the remaining chain budget', async () => {
    const endpoint = await serve(() => ({
      body: JSON.stringify({ decision: 'allow' }),
      delayMs: 200,
    }));
    const out = await callHook(
      { name: 'guard', endpoint, path: '/hook', timeoutMs: 5000 },
      req,
      50,
    );
    expect(out).toHaveProperty('error');
  });

  it('returns an error when the endpoint is unreachable', async () => {
    const out = await callHook(
      {
        name: 'guard',
        endpoint: 'http://127.0.0.1:1',
        path: '/hook',
        timeoutMs: 500,
      },
      req,
      10_000,
    );
    expect(out).toHaveProperty('error');
  });
});

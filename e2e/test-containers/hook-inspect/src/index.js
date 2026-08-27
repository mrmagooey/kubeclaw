/**
 * Hook Inspect Test Container
 *
 * Dependency-free hook server (plain node:http, no npm install), paired with
 * hook-mutate. Registered at a HIGHER `order` than hook-mutate so it runs
 * second in the chain and receives whatever hook-mutate produced — mutations
 * chain: "each hook sees the previous hook's output, not the original
 * request" (docs/HOOKS.md, src/hooks/dispatcher.ts). This container's whole
 * purpose is to make that propagation observable from outside the process:
 * it does nothing unless it sees hook-mutate's marker.
 *
 * - GET  /health -> 200 (governs K8s pod readiness only)
 * - POST /hook   ->
 *     tool.pre:  if arguments.query === MARKER, deny with a distinctive
 *                reason (proves the mutation reached this hook); otherwise
 *                allow.
 *     tool.post: `deny` is not a valid tool.post decision (src/hooks/types.ts
 *                parseHookResponse rejects it) — deliberately return it
 *                anyway when result === MARKER, so the dispatcher treats this
 *                hook as *failing* and resolves it via failurePolicy. The
 *                resulting "tool result suppressed by failing hook" log line
 *                names this exact malformed-response error, which only ever
 *                fires when the marker was actually seen. Otherwise allow.
 */
const http = require('node:http');

const PORT = parseInt(process.env.PORT || '8080', 10);
const MARKER = 'MUTATED_BY_HOOK_MARKER';

function log(message) {
  console.error(`[hook-inspect] ${message}`);
}

const server = http.createServer((req, res) => {
  if (req.method === 'GET' && req.url === '/health') {
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ status: 'healthy' }));
    return;
  }

  if (req.method === 'POST' && req.url === '/hook') {
    let body = '';
    req.on('data', (chunk) => (body += chunk));
    req.on('end', () => {
      let payload;
      try {
        payload = JSON.parse(body);
      } catch {
        log('malformed JSON body');
        res.writeHead(400).end();
        return;
      }

      res.setHeader('content-type', 'application/json');

      if (payload.point === 'tool.pre') {
        const q =
          payload.tool &&
          payload.tool.arguments &&
          payload.tool.arguments.query;
        if (q === MARKER) {
          log(
            'tool.pre saw the mutation marker — denying to prove propagation',
          );
          res.end(
            JSON.stringify({
              decision: 'deny',
              reason: 'hook-inspect saw the mutation marker at tool.pre',
            }),
          );
          return;
        }
        log(`tool.pre allow (no marker), query=${q}`);
        res.end(JSON.stringify({ decision: 'allow' }));
        return;
      }

      if (payload.point === 'tool.post') {
        if (payload.result === MARKER) {
          log(
            'tool.post saw the mutation marker — returning an intentionally ' +
              'invalid decision so the failure log proves propagation',
          );
          // `deny` is not valid at tool.post; this is deliberate.
          res.end(JSON.stringify({ decision: 'deny' }));
          return;
        }
        log(`tool.post allow (no marker), result=${payload.result}`);
        res.end(JSON.stringify({ decision: 'allow' }));
        return;
      }

      log(`unexpected point: ${payload.point}`);
      res.end(JSON.stringify({ decision: 'allow' }));
    });
    return;
  }

  log(`Unknown route: ${req.method} ${req.url}`);
  res.writeHead(404).end();
});

server.listen(PORT, () => {
  log(`Hook inspect test container listening on :${PORT}`);
});

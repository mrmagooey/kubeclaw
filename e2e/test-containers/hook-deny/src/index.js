/**
 * Hook Deny Test Container
 *
 * Dependency-free `tool.pre` hook server (plain node:http, no npm install):
 * - GET  /health -> 200 (governs K8s pod readiness only — hook dispatch does
 *   not consult health/lifecycle state, so an unhealthy hook is still
 *   dispatched to and fails closed under the default failurePolicy)
 * - POST /hook   -> denies the `search_web` tool, allows everything else
 *
 * Response shapes match what parseHookResponse (src/hooks/types.ts) accepts
 * at tool.pre: {"decision":"allow"} or {"decision":"deny","reason":"..."}.
 * `deny` is only ever returned when `point === 'tool.pre'` — `deny` is not a
 * valid tool.post decision (see src/hooks/types.ts), and this stub is
 * intentionally conservative about only denying at the point it's meaningful.
 */
const http = require('node:http');

const PORT = parseInt(process.env.PORT || '8080', 10);

function log(message) {
  console.error(`[hook-deny] ${message}`);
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

      const denied =
        payload.point === 'tool.pre' &&
        payload.tool &&
        payload.tool.name === 'search_web';

      log(
        `point=${payload.point} tool=${payload.tool && payload.tool.name} decision=${denied ? 'deny' : 'allow'}`,
      );

      res.end(
        JSON.stringify(
          denied
            ? { decision: 'deny', reason: 'denied by e2e hook' }
            : { decision: 'allow' },
        ),
      );
    });
    return;
  }

  log(`Unknown route: ${req.method} ${req.url}`);
  res.writeHead(404).end();
});

server.listen(PORT, () => {
  log(`Hook deny test container listening on :${PORT}`);
});

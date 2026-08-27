/**
 * Hook Mutate Test Container
 *
 * Dependency-free hook server (plain node:http, no npm install) that always
 * mutates rather than allowing/denying — the counterpart to hook-inspect,
 * which proves live whether a mutation actually propagated to the next hook
 * in the chain (see docs/HOOKS.md's "Mutations chain" note and
 * src/hooks/dispatcher.ts's applicable()/dispatchPreToolHooks/
 * dispatchPostToolHooks).
 *
 * - GET  /health -> 200 (governs K8s pod readiness only)
 * - POST /hook   ->
 *     tool.pre:  for tool "search_web", mutate arguments.query to MARKER;
 *                everything else is allowed unchanged.
 *     tool.post: mutate every result to MARKER, regardless of tool or
 *                original result content.
 *
 * Response shapes match what parseHookResponse (src/hooks/types.ts) accepts:
 * {"decision":"mutate","arguments":{...}} at tool.pre,
 * {"decision":"mutate","result":"..."} at tool.post.
 */
const http = require('node:http');

const PORT = parseInt(process.env.PORT || '8080', 10);
const MARKER = 'MUTATED_BY_HOOK_MARKER';

function log(message) {
  console.error(`[hook-mutate] ${message}`);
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
        if (payload.tool && payload.tool.name === 'search_web') {
          log(`tool.pre mutating search_web arguments to marker`);
          res.end(
            JSON.stringify({
              decision: 'mutate',
              arguments: { ...payload.tool.arguments, query: MARKER },
            }),
          );
          return;
        }
        log(`tool.pre allow tool=${payload.tool && payload.tool.name}`);
        res.end(JSON.stringify({ decision: 'allow' }));
        return;
      }

      if (payload.point === 'tool.post') {
        log(`tool.post mutating result to marker`);
        res.end(JSON.stringify({ decision: 'mutate', result: MARKER }));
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
  log(`Hook mutate test container listening on :${PORT}`);
});

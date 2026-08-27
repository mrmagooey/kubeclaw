/**
 * Hook Hang Test Container
 *
 * Dependency-free hook server (plain node:http, no npm install) that answers
 * /health for K8s readiness but deliberately never responds to POST /hook —
 * it reads and discards the body, then does nothing. The caller
 * (src/hooks/client.ts callHook) applies its own AbortSignal timeout, so this
 * always resolves as a hook failure, exercising the per-hook fail-closed path
 * (failurePolicy 'fail' denies at tool.pre / withholds the result at
 * tool.post) as distinct from hook-ENUMERATION failure, which fails open
 * (docs/HOOKS.md "Failure policy" section).
 */
const http = require('node:http');

const PORT = parseInt(process.env.PORT || '8080', 10);

function log(message) {
  console.error(`[hook-hang] ${message}`);
}

const server = http.createServer((req, res) => {
  if (req.method === 'GET' && req.url === '/health') {
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ status: 'healthy' }));
    return;
  }

  if (req.method === 'POST' && req.url === '/hook') {
    // Drain the body so the socket doesn't back up, then hang forever —
    // never call res.end(). The caller's own timeout does the rest.
    req.on('data', () => {});
    req.on('end', () => {
      log('received /hook POST — hanging deliberately, no response');
    });
    return;
  }

  log(`Unknown route: ${req.method} ${req.url}`);
  res.writeHead(404).end();
});

server.listen(PORT, () => {
  log(`Hook hang test container listening on :${PORT}`);
});

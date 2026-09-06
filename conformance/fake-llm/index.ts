/**
 * A fake OpenAI-compatible chat-completions server for
 * conformance/run-channel-conformance.sh. Self-contained and free of
 * any specific channel repo's assumptions — any channel image under test
 * points OPENAI_BASE_URL at this and gets a canned reply.
 */
import http from 'node:http';

const port = parseInt(process.env.FAKE_LLM_PORT ?? '4181', 10);
http
  .createServer((req, res) => {
    if (req.method !== 'POST') {
      res.writeHead(404);
      res.end();
      return;
    }
    let body = '';
    req.on('data', (c) => (body += c));
    req.on('end', () => {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(
        JSON.stringify({
          id: 'fake-1',
          object: 'chat.completion',
          created: Date.now(),
          model: 'fake',
          choices: [
            {
              index: 0,
              message: { role: 'assistant', content: 'echo-reply' },
              finish_reason: 'stop',
            },
          ],
        }),
      );
    });
  })
  .listen(port, () => console.log(`[fake-llm] listening on ${port}`));

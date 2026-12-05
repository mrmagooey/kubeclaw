// A scripted model for OpenClaw: an OpenAI-compatible endpoint that forwards to KubeClaw's e2e fake-llm.
//
// OpenClaw wraps what the user typed ("[Sat 2026-12-05 01:12 UTC] <text>\n\nRuntime: agent=... | ...") and fake-llm reads a
// directive only at the very start of a user message. This shim undoes that wrapping, so the test's message is the model's script
// exactly as in every other KubeClaw e2e test (`CALL_TOOL:<tool>:<json args>`; anything else is echoed). Nothing else is changed:
// the request (tools, tool results, streaming) and the response are passed through.
//
//   node model-shim.mjs <listen port> <upstream base url>      prints "SHIM_READY <port>" when listening
//
// The upstream is fake-llm itself, or the KubeClaw broker's catalog entry for it (`http://broker:8443/chat`): then
// MODEL_SHIM_TOKEN_FILE names a file holding a broker capability token, sent as `x-kubeclaw-token`.
// MODEL_SHIM_BIND is the listen address (default 127.0.0.1).
// Every chat request prints one line `SHIM_TOOLS <json array of the tool names the client offered>`, so a test can see exactly
// which tools OpenClaw put in front of its model.
import { readFileSync } from "node:fs";
import http from "node:http";

const [port, upstream] = [Number(process.argv[2]), (process.argv[3] ?? "").replace(/\/+$/, "")];
if (!port || !upstream) {
  console.error("usage: node model-shim.mjs <listen port> <fake-llm base url>");
  process.exit(2);
}

// "[<timestamp>] <text>\n\nRuntime: ..." -> "<text>"
function unwrap(text) {
  const m = /^\[[^\]\n]*\] ([\s\S]*?)(?:\n\nRuntime: [^\n]*)?$/.exec(text);
  return m ? m[1] : text;
}

function unwrapMessage(message) {
  if (message.role !== "user") return message;
  if (typeof message.content === "string") return { ...message, content: unwrap(message.content) };
  if (Array.isArray(message.content)) {
    return { ...message, content: message.content.map((p) => (p?.type === "text" && typeof p.text === "string" ? { ...p, text: unwrap(p.text) } : p)) };
  }
  return message;
}

http
  .createServer(async (req, res) => {
    const chunks = [];
    for await (const c of req) chunks.push(c);
    let body = Buffer.concat(chunks);
    if (req.method === "POST" && req.url.endsWith("/chat/completions")) {
      const json = JSON.parse(body.toString("utf8"));
      json.messages = (json.messages ?? []).map(unwrapMessage);
      console.log(`SHIM_TOOLS ${JSON.stringify((json.tools ?? []).map((t) => t?.function?.name ?? "").sort())}`);
      body = Buffer.from(JSON.stringify(json));
    }
    try {
      const up = await fetch(`${upstream}${req.url}`, {
        method: req.method,
        headers: {
          "content-type": req.headers["content-type"] ?? "application/json",
          ...(process.env.MODEL_SHIM_TOKEN_FILE ? { "x-kubeclaw-token": readFileSync(process.env.MODEL_SHIM_TOKEN_FILE, "utf8").trim() } : {}),
        },
        body: req.method === "GET" || req.method === "HEAD" ? undefined : body,
      });
      res.writeHead(up.status, { "content-type": up.headers.get("content-type") ?? "application/json" });
      if (up.body) for await (const chunk of up.body) res.write(chunk);
      res.end();
    } catch (e) {
      res.writeHead(502, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: { message: `model shim: upstream unreachable: ${e.message}` } }));
    }
  })
  .listen(port, process.env.MODEL_SHIM_BIND || "127.0.0.1", () => console.log(`SHIM_READY ${port}`));

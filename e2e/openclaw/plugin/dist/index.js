// OpenClaw tool plugin: KubeClaw as the governed execution backend.
//
// OpenClaw keeps its own agent loop and model. When its model wants something executed, it calls `kubeclaw_run`; the tool starts
// a KubeClaw agent run (`POST /v1/agent-runs`, API key as bearer) and follows it (`GET /v1/agent-runs/:id?wait=`) to a terminal
// status. What may run is decided in KubeClaw: the key's user and the API channel's ceiling role grant the tools, an
// approval-gated tool parks the run until its owner decides, every call is a Job behind the broker and is audited.
//
// Hand-written ESM (no build step): `openclaw plugins build --entry ./dist/index.js` regenerates openclaw.plugin.json from it.
//
// Environment (read at call time, never logged):
//   KUBECLAW_URL       base URL of the coordinator's admin listener, e.g. http://127.0.0.1:9002
//   KUBECLAW_API_KEY   a `kcak_...` key of a user granted `api:agent_runs` and the profile, or
//   KUBECLAW_API_KEY_FILE   a file holding that key (a mounted Secret; preferred in a pod: nothing in the environment)
import { readFileSync } from "node:fs";
import { defineToolPlugin } from "openclaw/plugin-sdk/tool-plugin";
import { Type } from "typebox";

function backend() {
  const url = process.env.KUBECLAW_URL;
  const file = process.env.KUBECLAW_API_KEY_FILE;
  const key = process.env.KUBECLAW_API_KEY || (file ? readFileSync(file, "utf8").trim() : "");
  if (!url || !key) throw new Error("KUBECLAW_URL and KUBECLAW_API_KEY (or KUBECLAW_API_KEY_FILE) must be set for the kubeclaw-runs plugin");
  return { url: url.replace(/\/+$/, ""), key };
}

async function call(method, path, { body, idempotencyKey, signal } = {}) {
  const { url, key } = backend();
  const headers = { authorization: `Bearer ${key}` };
  if (body !== undefined) headers["content-type"] = "application/json";
  if (idempotencyKey) headers["idempotency-key"] = idempotencyKey;
  const res = await fetch(`${url}${path}`, { method, headers, body: body === undefined ? undefined : JSON.stringify(body), signal });
  const text = await res.text();
  let json = null;
  try {
    json = JSON.parse(text);
  } catch {
    /* a non-JSON error body is reported as text below */
  }
  if (!res.ok) {
    const code = json?.code ?? "";
    const message = json?.message ?? json?.error ?? text.slice(0, 200);
    throw new Error(`KubeClaw refused ${method} ${path}: HTTP ${res.status} ${code} ${message}`.trim());
  }
  return json;
}

// The profiles this key may name (`GET /v1/agent-profiles`), read once per process. Only a diagnostic: the start decides, so a failed or
// stale listing never blocks a run, and the hard-coded default profile stays "general".
let profilesListed;
async function warnIfProfileUnavailable(profile, signal) {
  profilesListed ??= call("GET", "/v1/agent-profiles?limit=500", { signal }).then((page) => (page?.items ?? []).map((p) => p.name));
  try {
    const names = await profilesListed;
    if (!names.includes(profile)) {
      console.error(`[kubeclaw-runs] agent profile "${profile}" is not available to this key (available: ${names.join(", ") || "none"}); the start will be refused`);
    }
  } catch (err) {
    profilesListed = undefined; // try again next time
    console.error(`[kubeclaw-runs] could not list the available agent profiles: ${err.message}`);
  }
}

// What the model is given back: the run's outcome, never the key or the URL.
function view(run) {
  return {
    id: run.id,
    status: run.status,
    is_error: run.is_error === true,
    result: typeof run.result === "string" ? run.result : "",
    pending_approval_id: run.pending_approval_id ?? "",
  };
}

// The run started with this plugin's key, so the key may read the approval it is parked on (`GET /v1/agent-runs/:id/approval`): the log
// says what is waiting for approval: the tool and the arguments' digest, never the arguments themselves (a log is not where a call's data belongs).
// Never fatal, never given to the model.
async function logParkedApproval(id, approvalId, signal) {
  try {
    const a = await call("GET", `/v1/agent-runs/${id}/approval`, { signal });
    console.error(`[kubeclaw-runs] run ${id} waits for approval ${approvalId}: tool ${a.tool}, arguments digest ${a.arguments_sha256}`);
  } catch (e) {
    console.error(`[kubeclaw-runs] run ${id} waits for approval ${approvalId} (its details are not readable: ${e.message})`);
  }
}

async function follow(id, { waitForApproval, signal }) {
  let logged = "";
  for (;;) {
    signal?.throwIfAborted();
    const run = await call("GET", `/v1/agent-runs/${id}?wait=20`, { signal });
    if (run.status === "waiting" && run.pending_approval_id && run.pending_approval_id !== logged) {
      logged = run.pending_approval_id;
      await logParkedApproval(id, logged, signal);
    }
    // `terminal` is the server's word for "has ended": a new final status needs no change here.
    if (run.terminal) return view(run);
    if (run.status === "waiting" && !waitForApproval) return view(run);
  }
}

const RunView = Type.Object(
  {
    id: Type.String(),
    status: Type.String(),
    is_error: Type.Boolean(),
    result: Type.String(),
    pending_approval_id: Type.String(),
  },
  { additionalProperties: false },
);

export default defineToolPlugin({
  id: "kubeclaw-runs",
  name: "KubeClaw Runs",
  description: "Hand governed tool execution to a KubeClaw agent run.",
  tools: (tool) => [
    tool({
      name: "kubeclaw_run",
      label: "KubeClaw run",
      description:
        "Run a task in KubeClaw, the governed execution backend, and wait for its result. KubeClaw decides which tools the task may use and may hold it for a human approval.",
      workspaceAccess: false,
      parameters: Type.Object({
        task: Type.String({ description: "What the run should do." }),
        profile: Type.Optional(Type.String({ description: "KubeClaw agent profile. Default: general." })),
        approvals: Type.Optional(
          Type.Boolean({ description: "Let approval-gated tools park the run for its owner's decision instead of being unavailable." }),
        ),
        wait_for_approval: Type.Optional(
          Type.Boolean({ description: "Keep waiting while the run is parked on an approval (default true). False returns at once with status waiting." }),
        ),
        deadline_seconds: Type.Optional(Type.Integer({ minimum: 30, maximum: 86400 })),
      }),
      outputSchema: RunView,
      async execute({ task, profile, approvals, wait_for_approval, deadline_seconds }, _config, context) {
        const signal = context?.signal;
        const body = { profile: profile ?? "general", task };
        await warnIfProfileUnavailable(body.profile, signal);
        if (approvals) body.approvals = true;
        if (deadline_seconds) body.deadline_secs = deadline_seconds; // the tool parameter keeps its name; the API body field is `deadline_secs`
        const started = await call("POST", "/v1/agent-runs", { body, idempotencyKey: crypto.randomUUID(), signal });
        return follow(started.id, { waitForApproval: wait_for_approval !== false, signal });
      },
    }),
    tool({
      name: "kubeclaw_run_status",
      label: "KubeClaw run status",
      description: "Look at a KubeClaw run started earlier, optionally waiting for it to finish.",
      workspaceAccess: false,
      parameters: Type.Object({
        id: Type.String({ description: "The run id." }),
        wait: Type.Optional(Type.Boolean({ description: "Wait until the run ends (default false)." })),
      }),
      outputSchema: RunView,
      async execute({ id, wait }, _config, context) {
        if (!/^[0-9a-f-]{36}$/.test(id)) throw new Error("not a run id");
        if (wait) return follow(id, { waitForApproval: true, signal: context?.signal });
        return view(await call("GET", `/v1/agent-runs/${id}`, { signal: context?.signal }));
      },
    }),
  ],
});

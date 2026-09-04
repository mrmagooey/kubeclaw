# Developing a Channel

This guide is for **developers** who want to write a new KubeClaw channel type — the code that connects to a chat platform, delivers inbound messages to the harness, and sends outbound replies.

For **operators** installing an existing channel type into a running cluster, see [INSTALLING_A_CHANNEL.md](INSTALLING_A_CHANNEL.md).
For the full `Channel` interface reference (capabilities, JID conventions, attachment markers), see [ADDING_A_CHANNEL.md](ADDING_A_CHANNEL.md).

---

## A channel is an image

Every channel is its own OCI image — one self-contained pod that owns the agent loop, the LLM conversation, and IPC to the orchestrator. There is no shared build step in `kubeclaw-core`, no ConfigMap-delivered source, and no per-manifest mode flag selecting how the pod runs: whatever your image's entrypoint does at container start is how the channel runs.

**Don't start from scratch.** Clone [`kubeclaw-channel-template`](https://github.com/kubeclaw/kubeclaw-channel-template) — it already has the whole host wired to the wire protocol: the agent loop, SQLite, group queue, slash commands, the preprocessor chain (calling `service`-kind capabilities over `kubeclaw.capability.v1`), the hook dispatcher, skills store, MCP manager, and metrics. It ships with a working echo adapter as a starting point; swap that adapter for your platform's `Channel` implementation (see [The Channel / ChannelFactory contract](#the-channel--channelfactory-contract) below) and build the image.

Your image must:

- satisfy the **channel pod contract** in [docs/PROTOCOLS.md](PROTOCOLS.md) section 3 — the environment the orchestrator injects, the volumes it mounts, the `ready`/`error` status it expects, and the fact that it may speak only the streams in `kubeclaw.channel.v1` (the channel Redis ACL has no `GET`/`SET`), and
- pass the **conformance suite** — a fixture-driven check (fake orchestrator, fake LLM) that exercises a channel pod's Redis streams end to end. It is delivered by a later stage of the repo split; until it exists, contract compliance in `docs/PROTOCOLS.md` is the check to do by hand.

---

## The Channel / ChannelFactory contract

Every channel must implement the `Channel` interface (`src/types.ts`):

```typescript
export interface Channel {
  name: string; // unique type name, e.g. 'signal'
  connect(): Promise<void>; // establish platform connection
  sendMessage(jid: string, text: string): Promise<void>; // send outbound text
  isConnected(): boolean;
  ownsJid(jid: string): boolean; // true when this channel handles the JID
  disconnect(): Promise<void>;
  readonly capabilities?: ChannelCapabilities; // optional feature flags
}
```

Channels register using a `ChannelFactory` from `src/channels/registry.ts`:

```typescript
export type ChannelFactory = (opts: ChannelOpts) => Channel | null;
// opts.onMessage        — deliver an inbound message to storage
// opts.onChatMetadata   — register a chat / update its name
// opts.registeredGroups — read current group config
```

The factory returns `null` when credentials are missing; the host silently disables the channel in that case. See [ADDING_A_CHANNEL.md](ADDING_A_CHANNEL.md) for the full `ChannelCapabilities` reference and the JID prefix convention.

The template host builds a `ChannelSdk` (`src/channel-sdk/index.ts`, `buildChannelSdk()`) and hands it to your adapter's `register(sdk)` export — the SDK is the only surface your adapter touches from the host image; it never imports the host's `db.ts`, `config.ts`, or any other internal module directly.

**Core SDK members:**

| Member | Type | Purpose |
|---|---|---|
| `registerChannel` | `(type, factory) => void` | Register the channel factory (call once in `register`) |
| `logger` | pino logger | Structured logging |
| `readEnvFile` | `(keys: string[]) => Record<string,string>` | Read credentials from the env file mounted by the host |
| `assistantName` | `string` | The configured assistant name (for trigger matching) |
| `groupsDir` | `string` | Filesystem path to the `groups/` directory |

**Data-facade members** (only needed by channels that expose REST/data endpoints; pure transports like IRC use only the core members): `config`, `history`, `tasks`, `jobs`, `audit`, `diag`, `skills` — typed pass-throughs to the host's db, skill-store, and config. See the template repo's SDK reference for the full method list per facade.

**Minimal adapter skeleton:**

```js
// adapter/channel-entry.ts (template repo layout)
import MyClient from 'my-client-lib';

class MyChannel {
  name = 'my-channel';
  capabilities = {};

  constructor(cfg, opts, sdk) {
    this.cfg = cfg;
    this.opts = opts;
    this.sdk = sdk;
    this.client = null;
  }

  async connect() {
    this.client = new MyClient(this.cfg);
    this.client.on('message', (msg) => {
      const jid = `my-channel:${msg.room}`;
      this.opts.onChatMetadata(jid, new Date().toISOString(), msg.room, 'my-channel', true);
      this.opts.onMessage(jid, {
        id: `${Date.now()}`,
        chat_jid: jid,
        sender: msg.from,
        sender_name: msg.from,
        content: msg.text,
        timestamp: new Date().toISOString(),
        is_from_me: false,
      });
    });
    await this.client.connect();
    this.sdk.logger.info({ server: this.cfg.server }, 'my-channel connected');
  }

  async sendMessage(jid, text) { await this.client.send(jid, text); }
  isConnected()    { return this.client?.connected ?? false; }
  ownsJid(jid)     { return jid.startsWith('my-channel:'); }
  async disconnect() { await this.client?.disconnect(); }
}

function parseConfig(sdk) {
  const env = sdk.readEnvFile(['MY_SERVER', 'MY_TOKEN']);
  const server = process.env.MY_SERVER || env.MY_SERVER;
  const token  = process.env.MY_TOKEN  || env.MY_TOKEN;
  if (!server || !token) {
    sdk.logger.warn('my-channel: MY_SERVER and MY_TOKEN must be set');
    return null;
  }
  return { server, token };
}

export default function register(sdk) {
  sdk.registerChannel('my-channel', (opts) => {
    const cfg = parseConfig(sdk);
    if (!cfg) return null;
    return new MyChannel(cfg, opts, sdk);
  });
}
```

The factory returns `null` when credentials are missing — the channel is skipped without crashing the host.

---

## Channels with an external backend (sidecar)

Some channels cannot embed a client library — the library requires a native runtime, a separately-managed daemon, or a registration/linking step that must happen outside the agent loop. Signal is the canonical example: the reference implementation (`libsignal`) is native C and cannot run inside a pure-JS adapter. The solution is to run the third-party backend as a **sidecar container** in the same pod and let the adapter talk to it over `localhost`.

### When to use this

Use a sidecar when:

- The official client is a native binary or a Docker image, not a JS library (Signal, Matrix via element-web, etc.).
- The backend must maintain long-lived session state (a linked device, an XMPP connection) that outlives individual messages.
- The adapter communicates with the backend over a plain HTTP REST API.

Do NOT use a sidecar for pure-JS clients (Slack SDK, Telegram's `telegraf`, IRC) — those embed directly in the adapter.

### The `sidecar` manifest field

Declare the sidecar in the channel's manifest — `channelManifests.<type>.sidecar` in Helm values, or the `sidecar` argument to `register_channel_manifest` in the admin shell (see [INSTALLING_A_CHANNEL.md](INSTALLING_A_CHANNEL.md#signal) for the operator-facing walkthrough).

| Field | Type | Required | Purpose |
|---|---|---|---|
| `image` | `string` | yes | Container image for the backend (e.g. `bbernhard/signal-cli-rest-api:0.93`) |
| `port` | `number` | yes | Port the backend listens on inside the pod (the adapter reaches it at `http://localhost:<port>`) |
| `sessionMountPath` | `string` (absolute path) | yes | Filesystem path where the backend stores its session/account data (e.g. `/home/.local/share/signal-cli`) |
| `sessionStorageGi` | `number` | yes | Size in GiB for the per-instance session PVC |
| `env` | `{name, value}[]` | no | Extra environment variables for the sidecar container |
| `healthPath` | `string` | no | HTTP path for liveness/readiness probes on `<port>` (e.g. `/v1/health`) |
| `egressPorts` | `number[]` | no | Outbound TCP ports the sidecar needs beyond what the channel policy already allows (renders a per-channel `sidecar-egress` NetworkPolicy) |
| `apiUrlEnv` | `string` | no | Env-var name the channel adapter reads for the backend URL. When set, the orchestrator injects `{ name: apiUrlEnv, value: "http://localhost:<port>" }` into the channel container's env automatically |

### Pod topology

When a channel manifest has a `sidecar`, the steady-state Deployment contains **two containers**:

```
pod: kubeclaw-channel-<instance>
  ├── container: channel              (your image)
  │     env: SIGNAL_API_URL=http://localhost:8080   ← injected by apiUrlEnv
  │     volumeMounts:
  │       /app/groups      (groups PVC)
  │       /app/store       (store PVC)
  │       /data/sessions   (sessions PVC)
  │
  └── container: <type>-backend       (sidecar image, e.g. signal-backend)
        volumeMounts:
          <sessionMountPath>  (kubeclaw-channel-<instance>-auxsession PVC)
```

Key points:

- The sidecar container is named `<channel-type>-backend` (e.g. `signal-backend`).
- The adapter reaches the backend via `http://localhost:<port>` — no service discovery needed.
- The `kubeclaw-channel-<instance>-auxsession` PVC is mounted **exclusively on the sidecar**, not on the channel container.
- Pod `securityContext.fsGroup: 1000` is set when a sidecar is present, making the session PVC writable by a non-root backend user.

### Wiring the adapter via `apiUrlEnv`

Set `apiUrlEnv` to the env-var name your adapter reads for the backend base URL (e.g. `SIGNAL_API_URL`). The orchestrator then automatically injects `SIGNAL_API_URL=http://localhost:8080` into the channel container. In the adapter:

```js
const apiUrl = process.env.SIGNAL_API_URL || 'http://localhost:8080';
```

If `apiUrlEnv` is absent, nothing is injected — the adapter must hard-code or default the URL itself.

### Per-instance lifecycle

Each channel INSTANCE gets its own backend container and its own `auxsession` PVC. This means:

- Two Signal instances (`signal-personal` and `signal-work`) each have a separate linked device and separate PVC.
- The backend starts and stops with the channel pod — there is no shared daemon.
- `remove_channel` reaps the `auxsession` PVC along with the other per-channel PVCs.

### Egress networking

The `egressPorts` list generates a per-channel `kubeclaw-channel-<instance>-sidecar-egress` NetworkPolicy, allowing the pod egress on those ports. This is port-scoped, not domain-scoped — standard Kubernetes NetworkPolicy cannot restrict by FQDN. For FQDN-level allow-listing, enable Cilium (`ciliumNetworkPolicy.enabled=true`).

### Caveats

- **Stateful pod.** The session PVC makes the channel pod stateful. The session survives pod restarts, but cannot be trivially migrated. Plan accordingly.
- **Per-instance linking.** Each instance requires a separate account linking/registration step after the channel pod is running (see [INSTALLING_A_CHANNEL.md](INSTALLING_A_CHANNEL.md#signal)).
- **Third-party image.** The sidecar image is not built or audited by KubeClaw. Pin the image tag and review release notes before upgrading.

---

## Distributing a pre-built channel as a plugin `.js` (Path C)

If you'd rather not build a whole image, `src/channels/plugin-loader.ts` scans `/workspace/plugins/` for `*.js` files at startup and dynamically imports each one. Each plugin file must default-export a function matching `(ctx: ChannelPluginContext) => void` where `ctx = { registerChannel }`. This is documented fully in [ADDING_A_CHANNEL.md](ADDING_A_CHANNEL.md) and is unrelated to the image-based install path above — it is for dropping a pre-compiled channel into an existing pod without building a new image at all.

---

## Verifying your channel

Before shipping an image:

```bash
nvm use 22  # ensure Node 22 is on PATH
node --check adapter/channel-entry.js && echo OK   # or `tsc --noEmit` for a TS adapter
```

Run the template repo's own unit tests and, once available, its conformance check against a real Redis and a fake orchestrator/LLM (see [docs/PROTOCOLS.md](PROTOCOLS.md) section 3). Build the image, register it with `register_channel_manifest`, and `install_channel` a throwaway instance in a scratch namespace to confirm it reaches `ready` on its status stream.

---

## See also

- [ADDING_A_CHANNEL.md](ADDING_A_CHANNEL.md) — full `Channel` interface reference: JID conventions, `ChannelCapabilities`, attachment markers, plugin path
- [INSTALLING_A_CHANNEL.md](INSTALLING_A_CHANNEL.md) — operator guide for installing a finished channel type
- [PROTOCOLS.md](PROTOCOLS.md) — the wire contract your image must speak, and the channel pod contract in full

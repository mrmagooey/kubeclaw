# Installing a Channel or Capability

This guide is for **operators** who want to install an existing channel (Telegram, Slack, etc.) or capability (a service, MCP server, or model server) into a running KubeClaw deployment.

For developers who want to _write a brand-new channel TYPE_ (the code that connects to a chat platform), see [DEVELOPING_A_CHANNEL.md](DEVELOPING_A_CHANNEL.md) and [ADDING_A_CHANNEL.md](ADDING_A_CHANNEL.md). For other dev-time customization (modifying behavior, triggers, router), use the `/customize` Claude Code skill.

---

## Installing a channel

Every channel is **its own OCI image** — one container that owns the whole channel pod (agent loop, LLM conversation, IPC). There is no in-cluster build step and no adapter loaded from a ConfigMap. Installing a channel means telling the orchestrator which image serves a given channel type, then deploying a named instance from it. There are two front-ends for the same steady-state result:

- **(a) Admin shell** — `register_channel_manifest` then `install_channel`; good for interactive use and one-off instances.
- **(b) Declarative Helm** — `channelManifests` + `channels` values; deterministic, LLM-free, suitable for automation and GitOps.

Credentials reach the channel pod via environment variables sourced from its instance Secret either way.

### Two access modes for the admin shell

**TTY mode** (interactive shell inside the orchestrator pod):

```bash
kubectl -n kubeclaw exec -it deploy/kubeclaw-orchestrator -- node dist/admin-shell.js
```

**HTTP UI** (browser-based, requires `ADMIN_HTTP_PORT` and `ADMIN_HTTP_PASSWORD` set in your Helm values):

```bash
kubectl -n kubeclaw port-forward deploy/kubeclaw-orchestrator 8080:8080
# Open http://localhost:8080 in browser; auth with ADMIN_HTTP_USERNAME/PASSWORD
```

### (a) Admin shell: `register_channel_manifest` + `install_channel`

`register_channel_manifest` points a channel type at an OCI image. It validates the image against `CHANNEL_IMAGE_ALLOWLIST`, persists the manifest to SQLite, and triggers a reconcile of the `kubeclaw-channel-manifests` ConfigMap:

```
register_channel_manifest(
  channel_type="irc",
  image="ghcr.io/kubeclaw/channel-irc:1.0.0",
  http_port=4080,          # optional — omit if the channel doesn't serve HTTP
)
```

Optional fields: `jid_prefix` (defaults to `"<channel_type>:"`), `sidecar` (see [Channels with an external backend](#channels-with-an-external-backend-sidecar) below), `capabilities` (informational flags — see [ADDING_A_CHANNEL.md](ADDING_A_CHANNEL.md) for the full set; no core code branches on them).

Then deploy a named instance from the registered type:

```
install_channel(
  instance_name="irc-work",
  channel_type="irc",
  credentials={ "IRC_SERVER": "irc.work.example.com", "IRC_NICK": "kubeclaw-work" },
)
```

`credentials` becomes the instance's credentials Secret, injected into the pod via `envFrom`. This creates the steady-state Deployment (plus a Service and NetworkPolicy when the manifest has an `http_port`) — there is no separate bootstrap step.

**Multi-instance** — call `install_channel` again with a distinct `instance_name` against the same `channel_type`:

```
install_channel(instance_name="irc-work", channel_type="irc", credentials={...})
install_channel(instance_name="irc-personal", channel_type="irc", credentials={...})
```

Each instance gets its own Deployment (`kubeclaw-channel-irc-work`, `kubeclaw-channel-irc-personal`) and Secret.

Other useful admin shell tools: `list_channel_manifests` (lists Helm-baseline and admin-registered manifests), `remove_channel` (see [Removing a channel](#removing-a-channel) below).

**Upgrading a channel to a new image:** re-register the same `channel_type` with a new `image` tag via `register_channel_manifest`, then call `install_channel` again for each existing instance — it deploys the updated manifest to that instance's Deployment.

### (b) Declarative Helm

For automation, GitOps, or CI, declare the image-based manifest under `channelManifests.<type>` and the instance under `channels.<name>`: Helm-declared manifests are operator-authored and are not checked against `CHANNEL_IMAGE_ALLOWLIST`; the allowlist gates images registered at runtime through the admin shell, the same trust model as `TOOL_IMAGE_ALLOWLIST`.

```yaml
channelManifests:
  http:
    image: ghcr.io/kubeclaw/channel-http:1.0.0
    httpPort: 3000

channels:
  my-http:
    enabled: true
    type: http
    httpPort: 3000
    envVars:
      - name: HTTP_BASIC_USERS
        key: users # from Secret kubeclaw-channel-my-http
```

Apply with `helm upgrade --install kubeclaw ./helm/kubeclaw -n kubeclaw -f your-values.yaml`. Create the instance Secret first (`kubectl create secret generic kubeclaw-channel-my-http --from-literal=users=...`), or set `optional: true` on an `envVars` entry the channel doesn't require.

**Multi-instance** — use distinct keys under `channels:`, all pointing at the same `channelManifests` type via `type:`:

```yaml
channels:
  irc-work:
    enabled: true
    type: irc
    envVars:
      - name: IRC_SERVER
        key: server
  irc-personal:
    enabled: true
    type: irc
    envVars:
      - name: IRC_SERVER
        key: server
```

See `helm/kubeclaw/values.yaml` for the full field reference on both `channelManifests` and `channels`.

### Per-channel credentials

The table below lists what each channel type needs — note that most of these channel types are aspirational; check with your operator which channel images actually exist and are published before planning around one.

| Channel                  | Credentials needed                                      | Where to obtain                                                                                                                  |
| ------------------------ | --------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------- |
| `http`                   | Username:password pairs                                 | None (you choose them)                                                                                                           |
| `irc`                    | Server, nick, optional channels list                    | None (just the IRC server you want to join)                                                                                      |
| `oauth-webchat`          | OIDC issuer, client ID, client secret, allowed emails    | Your OIDC provider (Google Workspace, Okta, etc.)                                                                                |
| `telegram`               | Bot token                                                | Talk to [@BotFather](https://t.me/BotFather)                                                                                     |
| `discord`                | Bot token                                                | https://discord.com/developers/applications → Bot → Token                                                                        |
| `slack` _(aspirational)_ | Bot token + App token                                    | https://api.slack.com/apps → OAuth & Permissions / Socket Mode                                                                   |
| `whatsapp`               | Access token, Phone Number ID, Verify Token, App Secret  | Meta App Dashboard (see [WhatsApp](#whatsapp) below); requires HTTPS Ingress                                                     |
| `signal`                 | Phone number (E.164)                                     | See [Signal](#signal) below — the signal-cli sidecar is created with the channel pod; link the device afterward via port-forward |
| `imessage`               | BlueBubbles server URL, BlueBubbles password             | See [iMessage](#imessage) below — **requires a Mac running BlueBubbles** (https://bluebubbles.app)                               |
| `gmail` _(aspirational)_ | OAuth credentials                                        | Google Cloud project with Gmail API enabled                                                                                      |

### Signal

Signal is backed by a per-instance `bbernhard/signal-cli-rest-api` sidecar declared in the channel manifest. There is no separately-deployed shared Signal daemon — the sidecar is created automatically alongside the channel pod when you install a Signal instance.

**What the `sidecar` manifest field does:**

- Adds a second container (`signal-backend`) to the channel pod running `bbernhard/signal-cli-rest-api:0.93`.
- Creates a `kubeclaw-channel-<instance>-auxsession` PVC (5 GiB by default) mounted exclusively on the sidecar at `/home/.local/share/signal-cli`.
- Injects `SIGNAL_API_URL=http://localhost:8080` into the channel container automatically (via `apiUrlEnv`).
- Adds a per-channel `sidecar-egress` NetworkPolicy allowing outbound TCP 443 for Signal's infrastructure.

**Install:**

```
register_channel_manifest(
  channel_type="signal",
  image="ghcr.io/kubeclaw/channel-signal:1.0.0",
  sidecar={
    "image": "bbernhard/signal-cli-rest-api:0.93",
    "port": 8080,
    "sessionMountPath": "/home/.local/share/signal-cli",
    "sessionStorageGi": 5,
    "healthPath": "/v1/health",
    "egressPorts": [443],
    "apiUrlEnv": "SIGNAL_API_URL"
  },
)
install_channel(instance_name="signal-personal", channel_type="signal", credentials={ "SIGNAL_PHONE_NUMBER": "+61412345678" })
```

You will need the bot's E.164 phone number (e.g. `+61412345678`) as the only credential; the `SIGNAL_API_URL` is injected by the manifest and does not need to be provided.

**Linking the device (post-install — required):**

After the channel pod reaches Running state, link the Signal account. The session persists on the `auxsession` PVC and survives pod restarts.

1. Find the channel pod name:

   ```bash
   kubectl get pods -n kubeclaw -l app=kubeclaw-channel-<instance>
   ```

2. Port-forward into the pod (the sidecar listens on 8080):

   ```bash
   kubectl port-forward pod/<pod-name> 8080:8080 -n kubeclaw
   ```

3. Two paths:
   - **Link as secondary device (recommended):** Open `http://localhost:8080/v1/qrcodelink?device_name=kubeclaw` in a browser. On your phone: _Signal → Settings → Linked devices → +_ and scan the QR code. The bot sends/receives as your existing number.
   - **Register a dedicated number:** `POST http://localhost:8080/v1/register/<number>` (with captcha token), then `POST http://localhost:8080/v1/register/<number>/verify/<sms-code>`.

Once linked, the session is durable — the `auxsession` PVC keeps the linked-device credentials across pod restarts and upgrades.

**Multi-instance:** each instance gets its own sidecar, its own `auxsession` PVC, and therefore its own Signal device. You must link each instance separately.

For developer notes on the `sidecar` manifest field, see [DEVELOPING_A_CHANNEL.md](DEVELOPING_A_CHANNEL.md#channels-with-an-external-backend-sidecar).

### Telegram

No sidecar or external backend is needed — the bot token is the only credential required.

**Prerequisites:** Create a bot via [@BotFather](https://t.me/BotFather) on Telegram:

```
/newbot
# Answer the name prompts; BotFather gives you a token like:
# 7412345678:AAExampleTokenXXX
```

Keep this token secret — it is equivalent to a password for your bot.

**Admin shell:**

```
register_channel_manifest(channel_type="telegram", image="ghcr.io/kubeclaw/channel-telegram:1.0.0")
install_channel(
  instance_name="telegram-personal",
  channel_type="telegram",
  credentials={ "TELEGRAM_BOT_TOKEN": "7412345678:AAExampleTokenXXX" },
)
```

`TELEGRAM_BOT_USERNAME` (the `@botname` without the `@`) is optional but recommended.

**Declarative Helm:**

```yaml
channelManifests:
  telegram:
    image: ghcr.io/kubeclaw/channel-telegram:1.0.0

channels:
  telegram:
    enabled: true
    type: telegram
    envVars:
      - name: TELEGRAM_BOT_TOKEN
        key: token
      - name: TELEGRAM_BOT_USERNAME
        key: username
        optional: true
```

```bash
kubectl create secret generic kubeclaw-channel-telegram \
  --from-literal=token="7412345678:AAExampleTokenXXX" -n kubeclaw
```

Apply with `helm upgrade --install kubeclaw ./helm/kubeclaw -n kubeclaw -f your-values.yaml`.

**Multi-instance:** each instance needs its own bot token (i.e. two separate bots created via @BotFather), installed as distinct `install_channel` instances or distinct `channels:` keys with their own Secrets.

**Registering chats:** After the pod starts, add the bot to the chats you want it to monitor using the normal `register_group` admin shell flow. The channel listens for messages only in registered chats.

**Group trigger:** In group chats, a message must mention the assistant by name (e.g. `@Andy`) to trigger a response. Private chats respond to every message that passes the trigger pattern.

### Discord

No sidecar or external backend is needed — the bot token is the only credential required.

**Prerequisites:** Create a bot in the Discord Developer Portal:

1. Go to https://discord.com/developers/applications and click **New Application**.
2. Give your application a name (e.g. `KubeClaw`), then go to **Bot** in the left sidebar.
3. Click **Reset Token** to generate your bot token. Copy it — you will need it during install.
4. Under **Privileged Gateway Intents**, toggle **Message Content Intent** to **ON** and save.
   This step is mandatory. Without it the bot will receive empty messages in servers.
5. Under **OAuth2 → URL Generator**, select scopes `bot` and permissions `Send Messages` and
   `Read Message History`, then use the generated URL to invite the bot to your server.

**Admin shell:**

```
register_channel_manifest(channel_type="discord", image="ghcr.io/kubeclaw/channel-discord:1.0.0")
install_channel(
  instance_name="discord-personal",
  channel_type="discord",
  credentials={ "DISCORD_BOT_TOKEN": "MTIzNDU2Nzg5MDEyMzQ1Njc4OQ.EXAMPLE.abc123" },
)
```

**Declarative Helm:**

```yaml
channelManifests:
  discord:
    image: ghcr.io/kubeclaw/channel-discord:1.0.0

channels:
  discord:
    enabled: true
    type: discord
    envVars:
      - name: DISCORD_BOT_TOKEN
        key: token
```

```bash
kubectl create secret generic kubeclaw-channel-discord \
  --from-literal=token="MTIzNDU2Nzg5MDEyMzQ1Njc4OQ.EXAMPLE.abc123" -n kubeclaw
```

**Multi-instance:** each instance needs its own bot token stored in a distinct Secret.

**Registering channels:** After the pod starts, register the Discord channel IDs (not server IDs)
that the bot should monitor using `register_group` in the admin shell. The JID format is
`discord:<channelId>` — you can find the channel ID by right-clicking a channel in Discord with
Developer Mode enabled.

**Group trigger:** In server (guild) channels, a message must mention the assistant by name
(e.g. `@Andy`) to trigger a response. DM channels respond to every message.

**MessageContent intent note:** If you see `empty message content in guild` warnings in the pod
logs, the Message Content privileged intent is not enabled in the Developer Portal. Enable it
and the bot will start receiving message text immediately (no pod restart needed).

### Matrix

**IMPORTANT — Unencrypted rooms only (v1):** This channel runs in unencrypted mode. It does **not** call `initRustCrypto()`, so end-to-end encrypted rooms (rooms with the padlock icon in Element) will not work. The bot can only send and receive messages in rooms without E2EE. This is a deliberate design choice for v1 — it avoids the complexity of key management and the `@matrix-org/matrix-sdk-crypto-wasm` native binary.

**Prerequisites:** You need a Matrix bot account and its access token:

1. Create or use an existing Matrix account for the bot (e.g. on matrix.org or your own homeserver).

2. Obtain a long-lived access token — either:

   **Via Element Web / Desktop:**
   - Log in as the bot account.
   - Go to **Settings → Help & About → Advanced**.
   - Copy the **Access Token** value shown there.

   **Via the REST API (automated):**

   ```bash
   curl -XPOST -H "Content-Type: application/json" \
     -d '{"type":"m.login.password","user":"@botname:server","password":"secret"}' \
     https://your-homeserver/_matrix/client/v3/login
   ```

   The `access_token` field in the response is your token.

3. Invite the bot account to any rooms you want it to monitor.

4. Create rooms **without** end-to-end encryption. In Element: click **+** next to Rooms → do NOT enable "Enable end-to-end encryption" when creating.

**Admin shell:**

```
register_channel_manifest(channel_type="matrix", image="ghcr.io/kubeclaw/channel-matrix:1.0.0")
install_channel(
  instance_name="matrix-main",
  channel_type="matrix",
  credentials={
    "MATRIX_HOMESERVER_URL": "https://matrix.org",
    "MATRIX_USER_ID": "@mybot:matrix.org",
    "MATRIX_ACCESS_TOKEN": "syt_..."
  },
)
```

**JID scheme:** `matrix:<roomId>` where `roomId` is the full Matrix room ID including its internal colon, e.g. `matrix:!abc123:home.server`. Find the room ID in Element: **Room Settings → Advanced → Internal room ID**.

**Registering rooms:** After the channel pod starts, register rooms as KubeClaw groups using their Matrix JID:

```
register_group(jid="matrix:!abc123:home.server", name="my-room", trigger="@Andy")
```

**Capabilities:** `typing`. No `inboundImages` in v1 — image messages (`m.image`) are silently dropped; only `m.text` is processed. No `markdownOutput` (plain text only). No outbound media.

**Node version requirement:** The Matrix channel image must run Node ≥22 (required by matrix-js-sdk@41).

### WhatsApp

WhatsApp uses the **Meta WhatsApp Business Cloud API**. Inbound messages arrive via a webhook HTTP server (port 4080 by default); outbound messages are sent via HTTPS to `graph.facebook.com`.

**HTTPS/`ingress.tls` requirement:** Meta requires that your webhook callback URL uses HTTPS. You **must** configure TLS termination at the Ingress. Without HTTPS, the Meta webhook verification handshake will fail and no inbound messages will be received.

#### Meta App Setup

1. Go to https://developers.facebook.com/ and create or open a **Business App**.
2. Add the **WhatsApp** product to your app.
3. Under **WhatsApp → API Setup**, note your **Phone Number ID** (numeric string).
4. Create a **System User** and generate a long-lived **Access Token** with `whatsapp_business_messaging` permission.
5. Note your **App Secret** from **App Settings → Basic**.
6. After deploying the channel, go to **WhatsApp → Configuration → Webhooks**:
   - Set **Callback URL** to `https://<your-domain>/webhook` (must be HTTPS)
   - Set **Verify Token** to the value you will provide as `WHATSAPP_VERIFY_TOKEN`
   - Click **Verify and Save**
   - Subscribe to the **messages** webhook field

#### Admin shell

```
register_channel_manifest(channel_type="whatsapp", image="ghcr.io/kubeclaw/channel-whatsapp:1.0.0", http_port=4080)
install_channel(
  instance_name="whatsapp-business",
  channel_type="whatsapp",
  credentials={
    "WHATSAPP_ACCESS_TOKEN": "EAAxxxxxxxx...",
    "WHATSAPP_PHONE_NUMBER_ID": "123456789012345",
    "WHATSAPP_VERIFY_TOKEN": "my-random-verify-token",
    "WHATSAPP_APP_SECRET": "abcdef1234567890..."
  },
)
```

#### Declarative Helm values

```yaml
channelManifests:
  whatsapp:
    image: ghcr.io/kubeclaw/channel-whatsapp:1.0.0
    httpPort: 4080

channels:
  my-whatsapp:
    type: whatsapp
    enabled: true
    httpPort: 4080
    ingress:
      enabled: true
      host: whatsapp.example.com
      # REQUIRED: Meta mandates HTTPS for webhook delivery
      tls:
        - secretName: whatsapp-tls
          hosts:
            - whatsapp.example.com
    envVars:
      - name: WHATSAPP_ACCESS_TOKEN
        key: access-token
      - name: WHATSAPP_PHONE_NUMBER_ID
        key: phone-number-id
      - name: WHATSAPP_VERIFY_TOKEN
        key: verify-token
      - name: WHATSAPP_APP_SECRET
        key: app-secret
```

Create the Secret manually:

```bash
kubectl create secret generic kubeclaw-channel-my-whatsapp \
  --from-literal=access-token='EAAxxxxxxxx...' \
  --from-literal=phone-number-id='123456789012345' \
  --from-literal=verify-token='my-random-verify-token' \
  --from-literal=app-secret='abcdef1234567890...' \
  -n kubeclaw
```

#### JID scheme

| Conversation type | JID format                      |
| ------------------ | -------------------------------- |
| 1:1 chat           | `whatsapp:+14155238886` (E.164) |
| Group chat         | `whatsapp:group.<groupId>`      |

Register chats as groups using these JIDs in the orchestrator admin shell.

#### Capabilities (v1)

- **Text messages only** — inbound images and other media are delivered with an `[Attachment: unsupported in v1]` marker appended to any text
- `inboundImages: false`, `outboundMedia: false`
- No markdown rendering (plain text output)
- **1:1 messaging only** — the Cloud API supports sending to individual E.164 numbers (`whatsapp:+14155238886`) only; outbound to group JIDs (`whatsapp:group.<id>`) is not supported and will be dropped with a warning (v1 limitation)

### iMessage

> **⚠️ HARD EXTERNAL PREREQUISITE — a Mac running BlueBubbles is required.**
>
> iMessage is Apple-hardware-only. There is no Linux/container iMessage client.
> KubeClaw bridges iMessage through **BlueBubbles** (https://bluebubbles.app),
> a third-party open-source macOS app that exposes iMessage via a REST API.
> **You must run BlueBubbles on a Mac that has iMessage signed in**, and that
> Mac must be network-reachable from the Kubernetes cluster at all times while
> the channel is active.

The channel polls the BlueBubbles REST API on an interval (default 3 s) and tracks a `lastSeen` cursor to prevent duplicate delivery. **No `httpPort`** — the channel polls outbound; no inbound webhook server is needed.

#### BlueBubbles Setup

1. Download and install BlueBubbles from https://bluebubbles.app on a Mac that is signed into iMessage.
2. During BlueBubbles setup, set a **server password** and note the **server URL** (typically `http://<mac-local-ip>:<port>`).
3. Make the BlueBubbles URL reachable from your Kubernetes cluster. Options:
   - **Same local network**: use `http://<mac-ip>:<port>` directly.
   - **Reverse proxy / tunnel**: use ngrok, Cloudflare Tunnel, or a self-hosted proxy to expose the BlueBubbles port with a stable URL.
   - **Static IP or domain**: configure port forwarding on your router.
4. Verify reachability before installing:
   ```bash
   curl "http://<mac-ip>:<port>/api/v1/ping?password=<your-password>"
   # expect: {"status":200,"message":"pong"}
   ```

#### Admin shell

```
register_channel_manifest(channel_type="imessage", image="ghcr.io/kubeclaw/channel-imessage:1.0.0")
install_channel(
  instance_name="imessage-personal",
  channel_type="imessage",
  credentials={
    "IMESSAGE_BRIDGE_URL": "http://192.168.1.50:1234",
    "IMESSAGE_BRIDGE_PASSWORD": "your-bluebubbles-password"
  },
)
```

#### Declarative Helm values

```yaml
channelManifests:
  imessage:
    image: ghcr.io/kubeclaw/channel-imessage:1.0.0

channels:
  my-imessage:
    type: imessage
    enabled: true
    # No httpPort — iMessage uses polling, not webhooks
    envVars:
      - name: IMESSAGE_BRIDGE_URL
        key: bridge-url
      - name: IMESSAGE_BRIDGE_PASSWORD
        key: bridge-password
```

Create the Secret manually:

```bash
kubectl create secret generic kubeclaw-channel-my-imessage \
  --from-literal=bridge-url='http://192.168.1.50:1234' \
  --from-literal=bridge-password='your-bluebubbles-password' \
  -n kubeclaw
```

#### JID scheme

| Conversation type | JID format                       |
| ------------------ | ---------------------------------- |
| 1:1 (phone)        | `imessage:+14155238886` (E.164)  |
| 1:1 (email)        | `imessage:alice@example.com`     |
| Group chat         | `imessage:group.<chatGuid>`      |

The `chatGuid` for group chats comes from the BlueBubbles API (format: `iMessage;+;<uuid>`). Use the BlueBubbles web UI or API to find the GUID of an existing group chat.

Register chats as groups using these JIDs in the orchestrator admin shell.

#### Capabilities (v1)

- **Text messages only** — inbound images and other media are delivered with an `[Attachment: unsupported in v1]` marker prepended to any text
- No media capabilities declared (`capabilities: {}`)
- No markdown rendering (plain text output)
- Polling model: messages arrive within one poll interval (default 3 s) of being sent

#### Operational notes

- The Mac running BlueBubbles must remain **on, awake, and connected** for the channel to function. If the Mac sleeps or BlueBubbles stops, messages will be missed until it resumes (the poll cursor will skip ahead on reconnect — missed messages are not replayed).
- BlueBubbles handles iMessage authentication; no Apple ID credentials are stored in KubeClaw.

### Removing a channel

Use the `remove_channel` admin shell tool. It deletes the full per-channel resource set — Deployment, ServiceAccount, Services (including `-metrics`), Ingress, NetworkPolicy, all Secret name variants, and the PVCs (`groups`, `store`, `sessions`, `auxsession`). Failures are reported under a `FAILED` section; the operation never aborts early.

```
remove_channel(instanceName="irc-work")
```

---

## Installing a capability

Capabilities are configured via Helm values and applied with `helm upgrade`, or registered at runtime via the admin shell's `install_capability` tool. There are a few shapes depending on what the capability is.

### Capability shape decision tree

| If the capability is...                                                                                         | Install via...                                                                                                                                                                                                      |
| ----------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| A separate model server you'd run anyway (Ollama LLM, image vision API)                                         | Helm values `capabilities:` map                                                                                                                                                                                     |
| An MCP server exposing tools (calendar, weather, your own service)                                              | Helm values `mcpServers:` map                                                                                                                                                                                       |
| A preprocessing/indexing service implementing `kubeclaw.capability.v1` (RAG, voice transcription, image/PDF transforms) | A `kind: "service"` capability — install the spec via the admin shell (see "Installing a `service` capability" below).                                                                                             |
| An inline preprocessing pipeline that runs inside channel/orchestrator pods rather than as its own service       | Source code change via `/customize` (see ADDING_A_CHANNEL.md for the markers contract)                                                                                                                              |

### `capabilities:` example — `use-local-whisper`

Run a local Whisper STT server as a plain HTTP capability pod:

```yaml
# In your values overrides:
capabilities:
  whisper:
    image: onerahmet/openai-whisper-asr-webservice:v1.7.1
    port: 9000
    env:
      ASR_MODEL: base.en
    resources:
      requests:
        memory: 2Gi
        cpu: 500m
      limits:
        memory: 4Gi
        cpu: '2'
```

Apply with:

```bash
helm upgrade --install kubeclaw ./helm/kubeclaw -n kubeclaw -f your-values.yaml
```

Channel pods discover this via the orchestrator's discovery registry and call `http://kubeclaw-cap-whisper:9000/asr`.

### `mcpServers:` example — `ollama-tool`

Expose Ollama via MCP for channels that opt in:

```yaml
mcpServers:
  ollama:
    image: your-org/ollama-mcp-server:1.0.0
    port: 3000
    path: /mcp
    channels: [telegram] # only telegram channel sees this; empty list = all
    env:
      OLLAMA_HOST: http://ollama-server:11434
    resources:
      memoryRequest: 256Mi
      memoryLimit: 512Mi
```

### Inline-preprocessing capabilities — `/customize`

These previously had `/add-*` Claude skills that modified source files directly. They cannot be installed via Helm because they need to run _inside_ the channel or orchestrator pod's existing process:

| Capability     | What it does                                                                       | Where to add it                                                                                 |
| -------------- | ----------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------- |
| `image-vision` | Reads `[ImageAttachment: ...]` markers, resizes images, rewrites to `[Image: ...]` | New module `src/preprocessing/image-vision.ts` called from the orchestrator's preprocessing job |
| `pdf-reader`   | Extracts text from PDF attachments before the agent sees them                       | New module `src/preprocessing/pdf-reader.ts`                                                    |
| `parallel`     | Parallel skill execution support                                                     | Orchestrator router/runtime change                                                              |

Use the `/customize` Claude Code skill to add these; it'll ask the right questions and write the code following the existing patterns.

### Installing a `service` capability

The generic `kind: "service"` capability replaces the old `rag` and `transcription` kinds. Any image that implements `kubeclaw.capability.v1`'s `Preprocess`/`PostTurn`/`Health` RPCs (see [docs/PROTOCOLS.md](PROTOCOLS.md)) installs this way — a RAG service backed by Qdrant, a Whisper-class transcription service, or your own transform. Dedicated images (`kubeclaw-capability-rag`, `kubeclaw-capability-transcription`) are on the roadmap as separate repos; until they're published, point `image` at any image that speaks the protocol.

Spec (passed to the admin shell `install_capability` tool):

```json
{
  "kind": "service",
  "name": "whisper",
  "image": "ghcr.io/kubeclaw/capability-transcription:1.0.0",
  "port": 8080,
  "healthPath": "/healthz",
  "rpcs": ["preprocess"],
  "effect": "transform",
  "order": 100
}
```

Fields (all but `kind`, `name`, `image` are optional and default as shown):

- **`port`** — defaults to `8080`.
- **`healthPath`** — defaults to `/healthz`; superseded by `probe` if both are set.
- **`rpcs`** — RPCs of `CapabilityService` the image implements. Defaults to `["preprocess"]`.
- **`effect`** — `"transform"` or `"augment"`. `"augment"` (the default) services get the prompt only and may prefix it; their `persistedContent` is discarded. `"transform"` services additionally receive the raw bytes of any attachment referenced by a marker in the prompt (e.g. `[VoiceAttachment: attachments/raw/a.ogg]`) — this is how a voice-transcription or image/PDF transform reads the file without its own filesystem access.
- **`order`** — chain order among service preprocessors, ascending. Defaults to `100`.
- **`channels`** — ACL of channel types allowed to use this capability; empty/absent means all.

`resources`, `storage`, `scheduling`, `podSecurity`, `command`, `args`, `envFromSecrets` follow the same shape as every other capability kind — see `src/capabilities/types.ts`.

To invoke from the admin shell, describe what you want and the LLM will call
`install_capability` with the spec. You can also pass the spec directly in
a message: `install_capability(spec=<json above>)`.

After install, use `list_capabilities` to confirm the lifecycle reaches `ready`,
or `get_capability_logs(name="whisper")` to diagnose startup issues.

---

## See also

- [ADDING_A_CHANNEL.md](ADDING_A_CHANNEL.md) — for developers writing a brand-new channel TYPE
- [DEVELOPING_A_CHANNEL.md](DEVELOPING_A_CHANNEL.md) — packaging a channel as an image
- [PROTOCOLS.md](PROTOCOLS.md) — the wire contracts a channel or capability image must speak
- `helm/kubeclaw/values.yaml` — full Helm value reference with inline comments
- `/customize` Claude Code skill — for source-code customization (channel types, behavior, triggers)

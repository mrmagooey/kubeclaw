# KubeClaw v2 — IRC channel over the local-credential tunnel

**Branch:** `feat/v2-irc-channel` (from `v2` @ `307f46c`).
**Authority:** the user chose "IRC via Ergo" in place of Signal for now, after asking "Is there an alternative that can be better tested?" (2026-09-26). Builds on `docs/specs/2026-09-24-v2-m2e-tunnel.md` (piece A: CONNECT tunnel, `credential_mode: local`, TYP_TUNNEL) and `docs/specs/2026-09-26-v2-m2e-allowed-entries.md` (piece B: `allowed_entries`, `channel-token mint`). Designed via auto-develop; three coherence-review rounds, the third returning coherent: true.

## 1. Why, and what this proves

Signal cannot be proven in-cluster (real phone number, live Signal traffic). IRC over TLS exercises the same local-credential path end to end against a real server the e2e can run: the adapter holds its own credential, reaches its provider through the broker's CONNECT tunnel with a TYP_TUNNEL token minted by `channel-token mint`, and the broker sees only opaque TLS. It also re-establishes v1's IRC channel on v2.

**What this proves:** the tunnel plumbing, `credential_mode: local` and channel-token minting behind a complete, real adapter. **What it does not prove:** Signal's device registration and cryptographic sender identity. Those remain Signal-specific design work.

## 2. Decisions

| # | Decision |
|---|---|
| I1 | New crate `reference/channel-irc`: `lib.rs` (pure, unit-testable: IRC line parse/serialise, CAP/SASL state, mention detection, line splitting, CONNECT handshake, reply routing) and `main.rs` (config, the two loops), following `reference/channel-matrix`. |
| I2 | A minimal hand-written IRC client: `CAP LS/REQ` (`sasl`, `account-tag`, `message-tags`), `AUTHENTICATE PLAIN`, `NICK`/`USER`, `JOIN`, `PRIVMSG`, `PING`/`PONG`. The `irc` crate owns its transport and TLS and cannot run over a tunnelled stream. |
| I3 | Transport: raw `CONNECT <host:port>` to the broker with the tunnel token (same wire shape as `reference/channel-local`), then TLS (tokio-rustls) inside the tunnel to the IRC server. Custom CA via `KUBECLAW_IRC_CA_FILE` (default: webpki roots). Certificate verification is never disabled. |
| I4 | The IRC credential is the SASL PLAIN account password, read from a mounted Secret file (`KUBECLAW_IRC_PASSWORD_FILE`). The broker never sees it. |
| I5 | The tunnel token is minted with `kubeclaw-admin channel-token mint` for channel type `irc` (`allowed_entries: [irc-ergo]`) and read from `KUBECLAW_BROKER_TOKEN_FILE` fresh on every connect. |
| I6 | Sender identity: `native_identity` is the SASL account from the IRCv3 `account` message tag; the channel declares `verification: none`. **Channels:** a message with no account tag is dropped before reaching the coordinator; a coordinator turn error (e.g. the not-permitted refusal for an unlinked account) is logged as `irc_suppressed_turn_error target=<channel> msgid=<id>` and **not posted**. **DMs:** everything is forwarded (no account tag → anonymous) and turn errors are replied privately. This is a **deliberate break** from channel-http and channel-matrix, which always post a reply on error: IRC channels are public, and a refusal echoed to every passer-by is noise. There is exactly one send path for replies (mirroring channel-matrix's `reply_text_for`), which makes suppression terminal; a unit test pins that a suppressed error produces no outgoing line. |
| I7 | Scope: the configured channels (`KUBECLAW_IRC_CHANNELS`), answering only when addressed (`<nick>:` / `<nick>,` prefix or `@<nick>`), plus DMs to the bot. Conversation per channel and per DM peer account. |
| I8 | Replies: the manifest declares `streaming: false`, so only `OutboundEnd`'s final text is sent, split into lines that fit IRC's 512-byte line limit with the target and prefix accounted for, paced (≥500 ms between lines) to avoid server fakelag. |
| I9 | Liveness: the gRPC session loop and the IRC connection loop each reconnect with backoff (the existing `backoff_step` shape); the client sends `PING` every 60 s so the tunnel's 300 s idle timeout never fires on a quiet connection. |
| I10 | Dedupe: the IRCv3 `msgid` tag is the inbound idempotency key when present. |
| I11 | See §3 (e2e). |
| I12 | Ergo accounts in e2e are registered at test time via NickServ `REGISTER`; the e2e Ergo config turns email verification off. |
| I13 | Features: `streaming`, `attachments`, `threads`, `reactions` all `false`; `max_message_bytes: 4096`. |
| I14 | Scope: the adapter, e2e and docs. No Helm packaging (no v2 channel has it yet). |
| I15 | Token expiry: the token file is re-read on every reconnect, so an operator re-mints and updates the Secret without a restart. On a CONNECT 401/403 the adapter logs a distinct actionable error, `tunnel token rejected — re-mint with kubeclaw-admin channel-token mint`, and retries at a capped slow rate (not a tight loop). Automatic re-minting needs an in-cluster admin credential — a cross-channel design (matrix lacks it too); accepted risk and next-milestone candidate. |
| I16 | The adapter's coordinator credential is minted once by `kubeclaw-admin channel-instance create`, stored in a Secret, mounted at `KUBECLAW_CHANNEL_CREDENTIAL_FILE` and sent as `x-kubeclaw-channel-credential`. It is separate from the tunnel token. |
| I17 | The `irc` channel type is registered through the admin API (`kubeclaw-admin registry put channel`) with every field populated. Its `image` is a synthetic, well-formed digest string that Kubernetes never pulls (as `registry_authz_dod.rs` does for `http-dod-type`); the real Deployment uses `kubeclaw-channel-irc:e2e` with `imagePullPolicy: Never` from a static e2e manifest. |

## 3. Testing

Every negative test has a positive control differing only in the property under test.

- **Unit (`reference/channel-irc` lib):** line parse/serialise incl. tags; CAP/SASL negotiation state; mention detection (addressed vs not); line splitting at the byte limit (multi-byte text); reply routing (channel error suppressed and logged vs DM error replied; normal reply posted in both); CONNECT handshake status classification; token file re-read per connect.
- **Integration (in-process fakes):** against a fake IRC server, a full register → SASL → JOIN → PRIVMSG → reply flow with pacing and PING/PONG; a message without an account tag in a channel is not forwarded (control: with a tag it is); against a fake broker, CONNECT 401/403 → the distinct error and slow backoff (control: 200 proceeds).
- **e2e:** a real Ergo server `ergo-ext` at `192.168.58.12:6697` on the minikube bridge, with a self-signed certificate generated by `cluster-up.sh`, an `irc-ergo` Tunnel catalog entry and a `/32` broker-egress rule; the adapter as a cluster Deployment. A host-side test IRC client connects to Ergo directly.
  - **Positive:** SASL user `alice`, linked to a KubeClaw user, sends `kubeclaw: hello` in `#kubeclaw`; the reply arrives in the channel (fake LLM). Bounded on the reply arriving.
  - **Negative (I6), synchronised on a positive event:** unlinked user `bob` addresses the bot in `#kubeclaw`; the test waits (bounded) for the adapter's `irc_suppressed_turn_error target=#kubeclaw msgid=<bob's msgid>` log line, then asserts the channel buffer holds no bot message answering bob.
  - **Control:** the same `bob` sends a DM and receives the not-permitted refusal privately — the coordinator refused, the adapter is alive.
  - **Tunnel proof:** a broker `tunnel_audit` connect line for entry `irc-ergo` with `decision=allowed`.

## 4. Accepted risks and operator notes

1. **No automatic token re-mint (I15).** A reconnect after the tunnel token expires (≤24 h) fails until an operator re-mints; the adapter says so in its log.
2. **Sender identity is server-asserted, not cryptographic (I6).** The coordinator trusts the adapter's `account` tag (`verification: none`); a compromised adapter or IRC server can assert any account.
3. **Silent in-channel refusals (I6).** An unlinked user addressing the bot in a channel gets no reply; the refusal is only in the adapter log. DMs still explain.

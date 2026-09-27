# KubeClaw v2 — M2e piece B: `allowed_entries` and centralised channel-token minting

> **STATUS: IMPLEMENTED (2026-09-26), merged to `v2` (M2e piece B).**
> See `docs/PROJECT-STATE.md` §5f for the merged state and accepted risks
> 64-66.

**Branch:** `feat/v2-m2e-piece-b` (from `v2` @ `7919e8e`).
**Authority:** `docs/specs/2026-09-24-v2-m2e-tunnel.md` §2 (piece B row). Designed via auto-develop; the decision log below passed an independent coherence review (coherent: true), whose two requested clarifications are folded in (§2 scope statement, B11's required CLI change, §5 operator action).

## 1. Why

Piece A closed the *tool* path to a tunnel. It left the *operator* path open: a channel adapter's broker token is minted with whatever catalog ids the operator names — the offline `mint-workload-token` CLI checks nothing, and `POST /admin/tunnel-tokens` checks only that each id is *some* tunnel entry. Piece B lets a channel type declare which catalog entries it may ever be minted, and routes channel-token minting through one admin surface that enforces that declaration.

## 2. Scope — what this defends and what it does not

Defends: an operator minting a channel adapter token that names the wrong catalog entry (a Signal adapter handed another channel's tunnel, a brokered channel handed a credential it never declared), **when the token is minted through the coordinator's admin surface**.

Does not defend: an operator who holds the signing keyring file and uses the offline `mint-workload-token` CLI. That CLI has no database connection by design (it runs without a live coordinator), so it cannot read `allowed_entries`. It stays, because capability Deployments still need it; its help text and doc comment are changed to state that channel tokens must be minted through `kubeclaw-admin channel-token mint` (B11, a required deliverable). A keyring holder is already trusted (tunnel spec risk 5 / PROJECT-STATE risk 60).

## 3. Decisions

| # | Decision |
|---|---|
| B1 | The allow-list lives on the channel **type**: `channel_manifest.allowed_entries`. |
| B2 | Migration 0020 adds `allowed_entries TEXT[] NOT NULL DEFAULT '{}'`. Existing rows backfill empty — fail closed: nothing can be minted for them until re-PUT (§5). |
| B3 | `manifest-channel.schema.json` **requires** `allowed_entries`: an array of unique catalog-id strings; empty is allowed (a channel that needs no broker access). |
| B4 | Registration (`PUT` channel, `admin:channels`) refuses with 400: any id not in the catalog; for `credential_mode: local`, any non-Tunnel entry; for `brokered`, any Tunnel entry. Same shape and error style as the tool-manifest `unknown_credential_ids` / `tunnel_credential_ids` checks. |
| B5 | One route, `POST /admin/channel-tokens`, and one verb, `kubeclaw-admin channel-token mint`, mint **every** channel token. Token type follows the manifest: `brokered` → `KeyRing::mint` (TYP_BROKER), `local` → `KeyRing::mint_tunnel` (TYP_TUNNEL). `POST /admin/tunnel-tokens` and `tunnel-token mint` are **removed** (no users outside this repo; v2 unreleased). |
| B6 | Grant `admin:channel-tokens` replaces `admin:tunnel-tokens`. Grant-only: the route names no target principal, so no dominance guard (same ruling as piece A). |
| B7 | The token does not carry the channel type; `creds` are already scoped at mint time. |
| B8 | Request `{channel_type, workload, principal, entries?, ttl_secs?}`. `entries` omitted → all of `allowed_entries`; given → must be a subset (and non-empty, ≤64, no duplicates). Minting with an empty effective list is refused (400) — a token that names nothing is an operator error. TTL 1..=86400, default 86400, as piece A. |
| B9 | At mint time every requested entry is re-checked against the **current** catalog for existence and kind-vs-mode (the catalog may have drifted since registration); any failure refuses the whole request. |
| B10 | `catalog_drift`'s startup check also warns for channel manifests whose `allowed_entries` name a missing catalog entry. |
| B11 | The offline `mint-workload-token` CLI is unchanged in behaviour; its `--help` text and doc comment state that channel adapter tokens must be minted via `kubeclaw-admin channel-token mint`, and it remains the path for capability Deployments. |
| B12 | Narrowing `allowed_entries` does not revoke tokens already minted (stateless JWTs); TTL bounds exposure to ≤24h. |

Non-goals: capability-Deployment minting changes, per-instance allow-lists, token revocation, the Signal adapter.

## 4. Testing

Every negative test has a positive control differing only in the property under test.

- **Unit (coordinator/proto):** schema requires `allowed_entries` (control: present validates); registration validators — unknown id refused, local+Host refused, brokered+Tunnel refused (controls: matching kinds accepted); mint-side subset/default logic.
- **Integration:** migration 0020 backfills `'{}'` and keeps NOT NULL; `PUT` channel refusals per B4 with controls; `POST /admin/channel-tokens`: brokered → a token `verify` accepts with exactly the requested creds, local → a token `verify_tunnel` accepts; an entry outside `allowed_entries` refused (control: inside accepted); omitted entries → all allowed; empty allow-list → refused; requires `admin:channel-tokens`; the removed tunnel route returns 404; CLI binary test for `channel-token mint` (0600 `--credential-out`, no secret on stderr, refusal exits non-zero); `catalog_drift` warns for a dangling allowed entry.
- **e2e:** `identity.rs` and `matrix.rs` mint their brokered channel tokens via `kubeclaw-admin channel-token mint` instead of the offline CLI (proves the route live for brokered channels); `tunnel.rs` mints via the new verb; one live refusal — minting a tunnel entry outside the channel type's `allowed_entries` fails through the CLI, with the in-list mint as control.

## 5. Accepted risks and operator actions

1. **Offline CLI bypass (§2).** A keyring holder can still mint any channel token offline. Mitigation is procedural (B11 help text).
2. **No revocation on narrowing (B12).**
3. **`entries` default is the whole allow-list (B8).** An operator who omits `entries` gets everything the type allows, not what one workload needs.
4. **Operator action after upgrading (B2):** every existing channel type must be re-`PUT` with an `allowed_entries` list before `channel-token mint` will mint for it; until then minting is refused (fail closed). Already-minted tokens are unaffected until they expire.

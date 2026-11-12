//! Docs gate for triage batch A (#119 #120 #121 #126 #127 #128 #129 #133 #134 #135 #136 #137 #139 #141 #142 #143 #144 #148
//! #149 #151 #152 #153 #154 #156 #157 #158 #159 #160 #161 #162 #163 #164 #165 #166 #167 #168 #169 #170). No cluster: string
//! presence in the shipped docs, whitespace-normalised so a re-wrap does not break it. One test per doc file.
use std::path::PathBuf;

fn read_norm(rel: &str) -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("e2e crate has a parent").to_path_buf();
    let raw = std::fs::read_to_string(root.join(rel)).unwrap_or_else(|e| panic!("reading {rel}: {e}"));
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}
fn assert_mentions(name: &str, doc: &str, needles: &[&str]) {
    let missing: Vec<&&str> = needles.iter().filter(|n| !doc.contains(**n)).collect();
    assert!(missing.is_empty(), "{name} does not mention: {missing:?}");
}
fn assert_absent(name: &str, doc: &str, needles: &[&str]) {
    let present: Vec<&&str> = needles.iter().filter(|n| doc.contains(**n)).collect();
    assert!(present.is_empty(), "{name} still contains stale text: {present:?}");
}

#[test]
fn install_guide() {
    let d = read_norm("docs/INSTALL.md");
    assert_mentions(
        "INSTALL.md",
        &d,
        &[
            "the entry's host must be its `<service>.<namespace>.svc.cluster.local` name",
            "A missing clause shows up as an opaque `502 upstream request failed`",
            "### Several hosts for one `local` channel (#149)",
            "needs one entry per host:port, all named in the channel type's `allowed_entries`, and one egress clause per entry in `broker-tunnel-egress`",
            "**A NetworkPolicy has no FQDN match.**",
            "What breaks without each variable (all read in `CoordinatorConfig::from_env`; none stops the coordinator from starting):",
            "Admin OIDC login is disabled (`501 admin_oidc_disabled`); there is no fallback to the channel verifier.",
            "**Instances are DM-only.**",
            "**Anonymous senders need a quota bucket.**",
            "the coordinator log names the cause (`reason=\"anonymous_no_bucket\"`)",
            "**Rotate on a schedule, and use TLS.**",
            "**Issued tokens cannot be revoked within their TTL.**",
            "Mount the Secret as a directory, not with `subPath`",
            "Never use `subPath` for a credential: kubelet does not update a subPath mount",
            "it is account material, not a platform secret",
            "`conversation get <id>` shows one",
            "A capability that declares the principal-lifecycle hooks is told that a user was disabled or erased",
            "but events are not retroactive",
            "\"endpoint\": \"http://capability-echo.<ns>.svc.cluster.local:8080/mcp\"",
            "the coordinator's resolver has no search domains, so a short name such as `capability-echo` registers fine and then fails at call time",
            "The channel session credential on 9000 and 9001 never expires",
        ],
    );
    assert_absent(
        "INSTALL.md",
        &d,
        &[
            "No registered capability is told that a user was disabled or erased",
            "subPath: credential",
            "subPath: token",
        ],
    );
}

#[test]
fn admin_api() {
    let d = read_norm("docs/ADMIN-API.md");
    assert_mentions(
        "ADMIN-API.md",
        &d,
        &[
            "`kubeclaw-admin` prints the `message` followed by the `code` in parentheses, and starts a `404` with `not found: `.",
            "`cannot_disable_self`, `cannot_enable_self`, `cannot_erase_self`",
            "Enabling your own account returns `409 cannot_enable_self`.",
            "the caller themself (`409 cannot_disable_self`)",
            "| 409 | `cannot_erase_self` | the caller is the target",
            "An erased user's row stays as a disabled tombstone, so its username stays taken: a `POST` with it answers `409`.",
            "Tombstones are permanent and usernames are not reusable: there is no user delete",
            "### GET /admin/conversations/:id",
            "`404 not_found` for an unknown id. `kubeclaw-admin conversation get <id>`.",
            "this table only lists what a `PUT` itself checks",
            "containing `__`, starting or ending with `_`, or longer than 61 characters (`400 invalid_name`, `field: name`)",
            "more than 16 distinct names, or a name not matching `^[a-z0-9][a-z0-9-]{0,62}$`",
            "These are the checks at `PUT` time. They are not re-run later",
            "A manifest with neither `workload` nor `upstream` gets the scheme check",
        ],
    );
    assert_absent("ADMIN-API.md", &d, &["this one has no `code`, so do not key on it"]);
}

#[test]
fn capability_author_guide() {
    let d = read_norm("docs/capability-author-guide.md");
    assert_mentions(
        "capability-author-guide.md",
        &d,
        &[
            "### Capability names",
            "no `__`, no leading or trailing `_`, at most 61 characters",
            "`GET {broker_url}/keys.jwks` serves the same key ring as a standard JWK Set",
            "`/keys` is unchanged.",
            "\"endpoint\": \"http://docs-search.tools.svc.cluster.local:8080/mcp\"",
            "**Attachment handles.**",
            "fsGroup: 65532",
            "Without `fsGroup` the read fails with \"permission denied\" and the exchange never starts.",
            "Two capabilities that share a namespace share the policy, so they are not isolated from each other.",
            "The broker accepts a request body of up to 8 MiB on this path",
            "is refused with `413 request too large` before it reaches the third party.",
            "**An upstream inside the cluster.**",
            "ask the operator to check the egress clause and the entry's host name before you debug your own code",
            "The limit is on DISTINCT names (repeats are ignored)",
            "A `put` with an `http` endpoint succeeds but its response carries a `warnings` entry saying so.",
            "**`MCP-Protocol-Version` after `initialize`.**",
            "`initialize` itself does not carry it.",
            "**Principal-lifecycle events are opt-in and not retroactive.**",
            "erasing your copy is your hook's job",
            "`GET /keys` and `GET /keys.jwks` on `--keys-bind`",
            "a validly signed broker-typ token and tunnel-typ token, both with the correct `aud`, are rejected",
            "| C15 | probe token refused on tools/call (5m) |",
            "| C16 | lifecycle token refused on tools/call (5m) |",
            "C15 and C16 test the purpose fence.",
            "so only your capability can enforce it",
            "Read the changelog when you move to a newer tag.",
            "or a new suite check that fails a capability that passed the previous release's checks",
        ],
    );
    assert_absent(
        "capability-author-guide.md",
        &d,
        &["**There is no principal-lifecycle signal.**", "discards your answer"],
    );
}

#[test]
fn capability_server_guide() {
    let d = read_norm("docs/capability-server-guide.md");
    assert_mentions(
        "capability-server-guide.md",
        &d,
        &[
            "answer the closing `DELETE` with 200, 202, 204, 404 or 405",
            "After `initialize` the coordinator sends `MCP-Protocol-Version` (the version your `initialize` answer returned, else `2025-06-18`) on every request, including the notification and the `DELETE`.",
            "**Attachments reach a hook here, and a tool by handle.**",
            "A `tools/call` carries the model's arguments only, except to a `kubeclaw.on_tool_call` guard",
        ],
    );
}

#[test]
fn channel_adapter_guide() {
    let d = read_norm("docs/channel-adapter-guide.md");
    assert_mentions(
        "channel-adapter-guide.md",
        &d,
        &[
            "### State of a `credential_mode: local` adapter",
            "That is account material, not a platform secret.",
            "**Keep it on a PersistentVolumeClaim**",
            "**Run one writer.** Use `strategy: Recreate` and one replica",
            "**Rotate the session credential on a schedule.**",
            "Serve the coordinator listeners over TLS",
            "| `threads` | reserved: declaring it has no effect today.",
            "the coordinator neither sends nor reads either flag",
            "Conformance fails an adapter that sends an `Inbound.text` over the declared `max_message_bytes`, and declaring 0 skips the check.",
            "(including `consulted_links`, `redaction` and `presence`)",
            "inline that text into `Inbound.text` yourself",
            "the coordinator does not look `reply_to` up",
            "On a shared cluster, use listener TLS or a mesh: the channel credential crosses 9000 and 9001 on every call.",
            "| `Inbound.native_identity` | On `none` and `adapter_attested` instances: at most 256 characters, no control character (including NUL and newline).",
            "An empty value is not judged by this limit",
            "| `Inbound.idempotency_key`, `Inbound.native_message_id` | No limit of their own",
            "headers `x-kubeclaw-channel-instance: <instance id>` and `x-kubeclaw-channel-credential: <credential>`",
            "The channel-prefixed pair is the primary form.",
            "`x-kubeclaw-instance: <instance id>` with `Authorization: Bearer <credential>`, is a legacy alias and is still accepted on both the upload and the fetch",
            "the coordinator uses the channel-prefixed pair only, never a mix",
            "so a channel-prefixed instance with only a legacy credential is a `401`",
            "When your adapter refuses a file type, it tells the user itself, on the platform, in plain words",
            "for ownership on `oidc_jwt`, UNSPECIFIED means not-GROUP",
            "| `invalid_native_identity` | `native_identity` is over 256 characters or contains a control character",
            "### Anonymous senders need a quota bucket",
            "`reason=\"anonymous_no_bucket\"` on the turn's `turn finished` and failure lines; there is no audit row for it",
            "**A token cannot be revoked within its lifetime.**",
            "## 16a. Using the CONNECT tunnel",
            "x-kubeclaw-token: <tunnel token>",
            "**Authority matching.**",
            "The cap is per catalog entry and per broker process (per replica), not across all adapters, and is not configurable.",
            "**300 seconds idle.**",
            "**One host and port per entry.**",
            "The token is checked when the tunnel opens. An open tunnel is not cut when the token expires.",
            "Until v0.1.0 is published, build the harness from source at a commit:",
            "cargo install --git https://github.com/mrmagooey/kubeclaw.git --rev <sha> --locked --bin kubeclaw-conformance-channel kubeclaw-conformance-channel",
            "| `KUBECLAW_BROKER_CONNECT_ADDR` | `host:port` of the broker's CONNECT tunnel listener",
        ],
    );
}

#[test]
fn deploy_templates() {
    let t = read_norm("deploy/components/tunnel-egress/broker-tunnel-egress.yaml");
    assert_mentions(
        "broker-tunnel-egress.yaml",
        &t,
        &["name: broker-tunnel-egress", "NetworkPolicies are additive: this ADDS egress rules to the broker"],
    );
    let r = read_norm("deploy/reference/broker-egress-to-capability-namespace.yaml");
    assert_mentions("broker-egress-to-capability-namespace.yaml", &r, &["Without a matching clause the broker's connection is dropped at the network layer"]);
}

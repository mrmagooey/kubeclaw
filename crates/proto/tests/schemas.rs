use kubeclaw_proto::{validate, SchemaKind};
use serde_json::json;

#[test]
fn accepts_a_valid_tool_invocation() {
    // `arguments` carries a PATH, not a URL: the tool has no hardcoded host,
    // its base URL comes from the catalog's base_url_envs (spec 5.1).
    let v = json!({"tool":"http_get","arguments":{"path":"/status"},
                   "turn_id":"t1","workspace":"/workspace"});
    assert!(validate(SchemaKind::ToolInvocation, &v).is_ok());
}

#[test]
fn rejects_a_tool_invocation_missing_turn_id() {
    let v = json!({"tool":"http_get","arguments":{},"workspace":"/workspace"});
    let err = validate(SchemaKind::ToolInvocation, &v).unwrap_err();
    assert!(err.message.contains("turn_id"), "got: {}", err.message);
}

#[test]
fn accepts_a_valid_tool_result() {
    let v = json!({"content":[{"type":"text","text":"ok"}],"isError":false});
    assert!(validate(SchemaKind::ToolResult, &v).is_ok());
}

#[test]
fn rejects_a_tool_result_with_an_unknown_content_type() {
    let v = json!({"content":[{"type":"hologram","text":"ok"}],"isError":false});
    assert!(validate(SchemaKind::ToolResult, &v).is_err());
}

#[test]
fn rejects_a_tool_manifest_carrying_egress_hosts() {
    // Spec 3.1: the field was deliberately deleted. A manifest that still
    // declares it must be refused, not silently ignored.
    let v = json!({"name":"http_get","image":"ghcr.io/x@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                   "description":"d","args_json_schema":{},"credentials":[],
                   "timeout_seconds":30,"needs_workspace":false,
                   "egress_hosts":["evil.example.com"]});
    assert!(validate(SchemaKind::ManifestTool, &v).is_err());
}

#[test]
fn rejects_an_unpinned_image() {
    let v = json!({"name":"http_get","image":"ghcr.io/x:latest",
                   "description":"d","args_json_schema":{},"credentials":[],
                   "timeout_seconds":30,"needs_workspace":false});
    assert!(validate(SchemaKind::ManifestTool, &v).is_err());
}

#[test]
fn rejects_a_capability_tool_squatting_the_reserved_prefix() {
    // Spec 6.3: the whole `kubeclaw/` prefix is reserved.
    let v = json!({"name":"rag","image":"ghcr.io/x@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                   "endpoint":"http://rag:8080/mcp","credentials":[],
                   "hooks":["kubeclaw/on_turn_pre","kubeclaw/secretly_not_a_hook"]});
    assert!(validate(SchemaKind::ManifestCapability, &v).is_err());
}

#[test]
fn accepts_the_three_real_hook_names() {
    let v = json!({"name":"rag","image":"ghcr.io/x@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                   "endpoint":"http://rag:8080/mcp","credentials":[],
                   "hooks":["kubeclaw/on_turn_pre","kubeclaw/on_attachment",
                            "kubeclaw/on_turn_post"]});
    assert!(validate(SchemaKind::ManifestCapability, &v).is_ok());
}

#[test]
fn accepts_a_catalog_entry_with_no_credential() {
    // Spec 3.1: a passthrough route is an entry with no credential_ref.
    let v = json!({"entries":[{"id":"passthrough","host":"example.com","port":443,
                               "position":"header","base_url_envs":{}}]});
    assert!(validate(SchemaKind::Catalog, &v).is_ok());
}

#[test]
fn accepts_a_valid_range_entry() {
    let v = json!({"entries":[{"id":"range-probe","cidr":"192.168.49.0/24",
                               "ports":[18080],"position":"header","base_url_envs":{}}]});
    assert!(validate(SchemaKind::Catalog, &v).is_ok());
}

#[test]
fn rejects_a_catalog_entry_carrying_both_host_and_cidr() {
    // Spec E2: a mixed entry is rejected by the schema, not by application
    // code -- it must match neither oneOf branch (host+port present makes
    // it fail the Range branch's additionalProperties:false, and cidr+ports
    // present makes it fail the Host branch's, for the same reason).
    let v = json!({"entries":[{"id":"mixed","host":"example.com","port":443,
                               "cidr":"10.0.0.0/8","ports":[443],
                               "position":"header","base_url_envs":{}}]});
    assert!(validate(SchemaKind::Catalog, &v).is_err());
}

#[test]
fn rejects_a_catalog_entry_naming_auth_required() {
    // Spec E4: auth_required is computed in Rust and must never be
    // expressible in catalog JSON, so no operator typo can switch it off.
    // additionalProperties:false in both oneOf branches is what catches
    // this -- neither branch's properties list includes the key.
    let v = json!({"entries":[{"id":"anthropic","host":"api.anthropic.com","port":443,
                               "position":"header","base_url_envs":{},
                               "auth_required":false}]});
    assert!(validate(SchemaKind::Catalog, &v).is_err());
}

#[test]
fn rejects_a_range_entry_missing_ports() {
    let v = json!({"entries":[{"id":"range-probe","cidr":"192.168.49.0/24",
                               "position":"header","base_url_envs":{}}]});
    assert!(validate(SchemaKind::Catalog, &v).is_err());
}

#[test]
fn rejects_a_range_entry_with_a_port_out_of_bounds() {
    let v = json!({"entries":[{"id":"range-probe","cidr":"192.168.49.0/24",
                               "ports":[70000],"position":"header","base_url_envs":{}}]});
    assert!(validate(SchemaKind::Catalog, &v).is_err());
}

#[test]
fn rejects_a_range_entry_with_an_empty_ports_list() {
    // `minItems: 1` on `ports` -- distinct from the missing-`ports` case
    // above (that fails `required`, this fails `minItems` on a present but
    // empty array).
    let v = json!({"entries":[{"id":"range-probe","cidr":"192.168.49.0/24",
                               "ports":[],"position":"header","base_url_envs":{}}]});
    assert!(validate(SchemaKind::Catalog, &v).is_err());
}

#[test]
fn accepts_a_range_entry_with_a_single_port() {
    // Positive control for the empty-list rejection above: a one-element
    // `ports` list is the minimum valid case and must still be accepted.
    let v = json!({"entries":[{"id":"range-probe","cidr":"192.168.49.0/24",
                               "ports":[18080],"position":"header","base_url_envs":{}}]});
    assert!(validate(SchemaKind::Catalog, &v).is_ok());
}

#[test]
fn rejects_a_host_entry_missing_position() {
    // Coordinator ruling (Task 1 fix round 1, item 2): `CatalogEntry::position`
    // grew `#[serde(default)]` so a `Tunnel` entry (which never carries one)
    // can deserialize. That default makes the schema's `required` list the
    // only remaining gate keeping a Host entry from silently defaulting to
    // `CredentialPosition::Header` when the operator meant to declare one.
    let v = json!({"entries":[{"id":"anthropic","host":"api.anthropic.com","port":443,
                               "base_url_envs":{}}]});
    assert!(validate(SchemaKind::Catalog, &v).is_err());
}

#[test]
fn accepts_the_same_host_entry_with_position_present() {
    // Positive control for the rejection above.
    let v = json!({"entries":[{"id":"anthropic","host":"api.anthropic.com","port":443,
                               "position":"header","base_url_envs":{}}]});
    assert!(validate(SchemaKind::Catalog, &v).is_ok());
}

#[test]
fn rejects_a_range_entry_missing_position() {
    // Same concern as the Host case above, for the Range branch.
    let v = json!({"entries":[{"id":"range-probe","cidr":"192.168.49.0/24",
                               "ports":[18080],"base_url_envs":{}}]});
    assert!(validate(SchemaKind::Catalog, &v).is_err());
}

#[test]
fn accepts_the_same_range_entry_with_position_present() {
    // Positive control for the rejection above.
    let v = json!({"entries":[{"id":"range-probe","cidr":"192.168.49.0/24",
                               "ports":[18080],"position":"header","base_url_envs":{}}]});
    assert!(validate(SchemaKind::Catalog, &v).is_ok());
}

#[test]
fn rejects_a_channel_manifest_with_an_unknown_credential_mode() {
    let v = json!({"type":"http","image":"ghcr.io/x@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                   "credential_mode":"yolo","verification":"none",
                   "features":{"streaming":true,"attachments":false,"threads":false,
                               "reactions":false,"max_message_bytes":65536}});
    assert!(validate(SchemaKind::ManifestChannel, &v).is_err());
}

#[test]
fn rejects_a_channel_manifest_with_an_unknown_verification_scheme() {
    // Risk 13 (M2d spec §3/M4): `verification` is a closed enum, so a
    // manifest cannot invent a fourth scheme the coordinator has no
    // dispatch arm for.
    let v = json!({"type":"http","image":"ghcr.io/x@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                   "credential_mode":"brokered","verification":"telepathy",
                   "features":{"streaming":true,"attachments":false,"threads":false,
                               "reactions":false,"max_message_bytes":65536}});
    assert!(validate(SchemaKind::ManifestChannel, &v).is_err());
}

#[test]
fn accepts_each_of_the_three_verification_schemes() {
    for verification in ["none", "oidc_jwt", "matrix_event"] {
        let v = json!({"type":"http","image":"ghcr.io/x@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                       "credential_mode":"brokered","verification":verification,
                       "allowed_entries":[],
                       "features":{"streaming":true,"attachments":false,"threads":false,
                                   "reactions":false,"max_message_bytes":65536}});
        assert!(
            validate(SchemaKind::ManifestChannel, &v).is_ok(),
            "verification = {verification:?} must be accepted"
        );
    }
}

#[test]
fn a_channel_manifest_missing_allowed_entries_is_rejected() {
    let v = json!({
        "type": "signal", "image": "ghcr.io/x/signal@sha256:".to_string() + &"0".repeat(64),
        "credential_mode": "local", "verification": "none",
        "features": {"streaming": false, "attachments": false, "threads": false,
                     "reactions": false, "max_message_bytes": 1024}
    });
    assert!(validate(SchemaKind::ManifestChannel, &v).is_err());
}

#[test]
fn a_channel_manifest_with_an_empty_allowed_entries_is_accepted() {
    let v = json!({
        "type": "signal", "image": "ghcr.io/x/signal@sha256:".to_string() + &"0".repeat(64),
        "credential_mode": "local", "verification": "none", "allowed_entries": [],
        "features": {"streaming": false, "attachments": false, "threads": false,
                     "reactions": false, "max_message_bytes": 1024}
    });
    assert!(validate(SchemaKind::ManifestChannel, &v).is_ok());
}

#[test]
fn a_channel_manifest_with_duplicate_allowed_entries_is_rejected() {
    let v = json!({
        "type": "signal", "image": "ghcr.io/x/signal@sha256:".to_string() + &"0".repeat(64),
        "credential_mode": "local", "verification": "none",
        "allowed_entries": ["tunnel-echo", "tunnel-echo"],
        "features": {"streaming": false, "attachments": false, "threads": false,
                     "reactions": false, "max_message_bytes": 1024}
    });
    assert!(validate(SchemaKind::ManifestChannel, &v).is_err());
}

#[test]
fn rejects_a_short_digest_that_is_not_a_real_sha256() {
    // "@sha256:abc" pins nothing. A 64-hex-char digest is the whole point
    // of digest pinning (spec §6.4) — a permissive pattern silently
    // reintroduces mutable-tag deploys.
    let v = json!({"name":"http_get","image":"ghcr.io/x@sha256:abc",
                   "description":"d","args_json_schema":{},"credentials":[],
                   "timeout_seconds":30,"needs_workspace":false});
    assert!(validate(SchemaKind::ManifestTool, &v).is_err());
}

#[test]
fn rejects_a_tool_name_under_the_reserved_prefix() {
    // Spec §6.3 reserves the whole `kubeclaw/` prefix. Here that falls out of
    // `^[a-z0-9_]+$` excluding `/` at all — there is no separate lookahead,
    // and this test exists so that widening the character class fails loudly.
    // Runtime enforcement against tool names a capability exposes over MCP is
    // M2's job; M1 has no MCP client.
    let v = json!({"name":"kubeclaw/on_turn_pre",
                   "image":"ghcr.io/x@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                   "description":"d","args_json_schema":{},"credentials":[],
                   "timeout_seconds":30,"needs_workspace":false});
    assert!(validate(SchemaKind::ManifestTool, &v).is_err());
}

#[test]
fn accepts_a_valid_channel_instance() {
    let v = json!({"id":"http-dod","type":"http","config":{"webhook_secret_env":"WEBHOOK_SECRET"}});
    assert!(validate(SchemaKind::ManifestChannelInstance, &v).is_ok());
}

#[test]
fn accepts_a_channel_instance_with_an_empty_config_object() {
    let v = json!({"id":"http-empty","type":"http","config":{}});
    assert!(validate(SchemaKind::ManifestChannelInstance, &v).is_ok());
}

/// A2, the property under test: the rewritten schema is `{id, type,
/// config}` only -- the stale shape's `credential_ref` (a k8s Secret-ref
/// object) and `ceiling_role` (a name string) are both now unrecognized
/// properties under `additionalProperties: false`, not merely
/// wrong-shaped values for fields that no longer exist. Mutation that
/// must make this fail: drop `additionalProperties: false` from the
/// rewritten schema.
#[test]
fn rejects_the_stale_credential_ref_and_ceiling_role_fields() {
    let v = json!({
        "id": "http-stale", "type": "http", "config": {},
        "credential_ref": {"kind": "Secret", "name": "x", "key": "y"},
        "ceiling_role": "some-role"
    });
    let err = validate(SchemaKind::ManifestChannelInstance, &v).unwrap_err();
    assert!(
        err.message.contains("additional")
            || err.message.contains("credential_ref")
            || err.message.contains("ceiling_role"),
        "got: {}",
        err.message
    );
}

#[test]
fn rejects_a_channel_instance_missing_type() {
    let v = json!({"id":"http-notype","config":{}});
    let err = validate(SchemaKind::ManifestChannelInstance, &v).unwrap_err();
    assert!(err.message.contains("type"), "got: {}", err.message);
}

#[test]
fn rejects_a_channel_instance_id_with_an_uppercase_or_underscore_character() {
    let v = json!({"id":"HTTP_dod","type":"http","config":{}});
    assert!(validate(SchemaKind::ManifestChannelInstance, &v).is_err());
}

#[test]
fn rejects_a_channel_instance_id_containing_a_slash() {
    // Positive control for the id pattern differs from the valid case only
    // in the `id` field: a `/` must be rejected the same way an uppercase
    // letter is.
    let v = json!({"id":"http/dod","type":"http","config":{}});
    assert!(validate(SchemaKind::ManifestChannelInstance, &v).is_err());
}

#[test]
fn rejects_a_channel_instance_with_a_non_object_config() {
    let v = json!({"id":"http-dod","type":"http","config":"not-an-object"});
    assert!(validate(SchemaKind::ManifestChannelInstance, &v).is_err());
}

#[test]
fn accepts_a_valid_tunnel_entry() {
    let v = json!({"entries":[{"id":"tunnel-echo","tunnel_host":"tcp-echo.kubeclaw-e2e.svc.cluster.local",
                               "tunnel_port":9000}]});
    assert!(validate(SchemaKind::Catalog, &v).is_ok());
}

#[test]
fn rejects_a_tunnel_entry_carrying_a_cidr() {
    // T2: a CIDR tunnel is rejected outright -- naming fields from both the
    // Tunnel and Range shapes must match neither oneOf branch.
    let v = json!({"entries":[{"id":"mixed","tunnel_host":"x","tunnel_port":9000,
                               "cidr":"10.0.0.0/8","ports":[9000]}]});
    assert!(validate(SchemaKind::Catalog, &v).is_err());
}

#[test]
fn rejects_a_tunnel_entry_carrying_a_credential_ref() {
    // A tunnel is never stamped -- credential_ref has no meaning here, and
    // the schema must not silently accept and ignore one.
    let v = json!({"entries":[{"id":"tunnel-echo","tunnel_host":"x","tunnel_port":9000,
                               "credential_ref":{"kind":"Secret","name":"n","key":"k"}}]});
    assert!(validate(SchemaKind::Catalog, &v).is_err());
}

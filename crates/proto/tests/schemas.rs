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
fn mixed_entry_error_lists_field_names() {
    // Proof that the improved error message lists field names that caused
    // the oneOf rejection, not just the boilerplate "is not valid under any
    // of the schemas listed in the 'oneOf' keyword" message.
    let v = json!({"entries":[{"id":"mixed","host":"example.com","port":443,
                               "cidr":"10.0.0.0/8","ports":[443],
                               "position":"header","base_url_envs":{}}]});
    let err = validate(SchemaKind::Catalog, &v).unwrap_err();
    // The error should mention the offending fields (host, port, cidr, or ports)
    // or at minimum the constraints of both branches, not just the oneOf boilerplate.
    assert!(
        err.message.contains("host")
            || err.message.contains("cidr")
            || err.message.contains("port")
            || err.message.contains("ports")
            || err.message.contains("additional"),
        "error should mention specific field names; got: {}",
        err.message
    );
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
                       "features":{"streaming":true,"attachments":false,"threads":false,
                                   "reactions":false,"max_message_bytes":65536}});
        assert!(
            validate(SchemaKind::ManifestChannel, &v).is_ok(),
            "verification = {verification:?} must be accepted"
        );
    }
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

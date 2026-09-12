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
    let v = json!({"name":"http_get","image":"ghcr.io/x@sha256:abc",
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
    let v = json!({"name":"rag","image":"ghcr.io/x@sha256:abc",
                   "endpoint":"http://rag:8080/mcp","credentials":[],
                   "hooks":["kubeclaw/on_turn_pre","kubeclaw/secretly_not_a_hook"]});
    assert!(validate(SchemaKind::ManifestCapability, &v).is_err());
}

#[test]
fn accepts_the_three_real_hook_names() {
    let v = json!({"name":"rag","image":"ghcr.io/x@sha256:abc",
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
fn rejects_a_channel_manifest_with_an_unknown_credential_mode() {
    let v = json!({"type":"http","image":"ghcr.io/x@sha256:abc",
                   "credential_mode":"yolo","verified_identity":false,
                   "features":{"streaming":true,"attachments":false,"threads":false,
                               "reactions":false,"max_message_bytes":65536}});
    assert!(validate(SchemaKind::ManifestChannel, &v).is_err());
}

#![cfg(feature = "schemas")]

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

/// A tool may declare that it needs an operator egress profile (`network: "profile"`, as a sandbox does). The member only
/// declares the requirement: it cannot say what the pod may reach, so `"profile"` is its only value.
#[test]
fn accepts_a_tool_manifest_declaring_network_profile() {
    let v = json!({"name":"http_get","image":"ghcr.io/x@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                   "description":"d","args_json_schema":{},"credentials":[],
                   "timeout_seconds":30,"needs_workspace":false,"network":"profile"});
    assert!(validate(SchemaKind::ManifestTool, &v).is_ok());
}

#[test]
fn rejects_a_tool_network_other_than_profile() {
    for bad in [json!("broker"), json!("none"), json!(true), json!("")] {
        let v = json!({"name":"http_get","image":"ghcr.io/x@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                       "description":"d","args_json_schema":{},"credentials":[],
                       "timeout_seconds":30,"needs_workspace":false,"network":bad});
        assert!(validate(SchemaKind::ManifestTool, &v).is_err(), "network {bad} must be refused");
    }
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
fn accepts_the_dotted_hook_aliases_and_rejects_a_dotted_near_miss() {
    let base = |hooks: serde_json::Value| {
        json!({"name":"rag","image":"ghcr.io/x@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                   "endpoint":"http://rag:8080/mcp","credentials":[],"hooks":hooks})
    };
    let ok = base(json!([
        "kubeclaw.on_turn_pre",
        "kubeclaw.on_attachment",
        "kubeclaw.on_turn_post",
        "kubeclaw.on_principal_disabled",
        "kubeclaw.on_principal_enabled",
        "kubeclaw.on_principal_erased"
    ]));
    assert!(validate(SchemaKind::ManifestCapability, &ok).is_ok());
    assert!(validate(
        SchemaKind::ManifestCapability,
        &base(json!(["kubeclaw.on_bogus"]))
    )
    .is_err());
    assert!(validate(
        SchemaKind::ManifestCapability,
        &base(json!(["kubeclaw.secretly_not_a_hook"]))
    )
    .is_err());
}

#[test]
fn accepts_the_three_lifecycle_hook_names_and_rejects_a_fourth() {
    let ok = json!({"name":"rag","image":"ghcr.io/x@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                    "endpoint":"http://rag:8080/mcp","credentials":[],
                    "hooks":["kubeclaw/on_principal_disabled","kubeclaw/on_principal_enabled",
                             "kubeclaw/on_principal_erased"]});
    assert!(validate(SchemaKind::ManifestCapability, &ok).is_ok());
    let bad = json!({"name":"rag","image":"ghcr.io/x@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                     "endpoint":"http://rag:8080/mcp","credentials":[],
                     "hooks":["kubeclaw/on_principal_deleted"]});
    assert!(validate(SchemaKind::ManifestCapability, &bad).is_err());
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
fn position_objects_are_validated_in_both_catalog_arms() {
    let wrap = |range: bool, pos: serde_json::Value| {
        if range {
            json!({"entries":[{"id":"r","cidr":"192.168.49.0/24","ports":[1],"position":pos,"base_url_envs":{}}]})
        } else {
            json!({"entries":[{"id":"h","host":"example.com","port":443,"position":pos,"base_url_envs":{}}]})
        }
    };
    for range in [false, true] {
        for ok in [
            json!({"type":"header","name":"X-Token"}),
            json!({"type":"query","param":"api_key"}),
            json!({"type":"json_body","field":"api_key"}),
        ] {
            assert!(
                validate(SchemaKind::Catalog, &wrap(range, ok.clone())).is_ok(),
                "range={range} {ok}"
            );
        }
        for bad in [
            json!({"type":"header","name":""}),
            json!({"type":"header","name":"a".repeat(65)}),
            json!({"type":"header","name":"bad name"}),
            json!({"type":"header","name":"a_b"}),
            json!({"type":"query","param":""}),
            json!({"type":"query","param":"a b"}),
            json!({"type":"json_body","field":"a/b"}),
            json!({"type":"header","name":"X","extra":1}),
            json!({"type":"header"}),
            json!({"type":"cookie","name":"x"}),
            json!({"type":"query","name":"x"}),
        ] {
            assert!(
                validate(SchemaKind::Catalog, &wrap(range, bad.clone())).is_err(),
                "range={range} {bad}"
            );
        }
    }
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
    for verification in ["none", "oidc_jwt", "matrix_event", "adapter_attested"] {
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

/// A2, the property under test: `credential_ref` (a k8s Secret-ref object)
/// is still an unrecognized property under `additionalProperties: false`.
/// Mutation that must make this fail: drop `additionalProperties: false`
/// from the schema.
#[test]
fn rejects_the_stale_credential_ref_field() {
    let v = json!({
        "id": "http-stale", "type": "http", "config": {},
        "credential_ref": {"kind": "Secret", "name": "x", "key": "y"}
    });
    let err = validate(SchemaKind::ManifestChannelInstance, &v).unwrap_err();
    assert!(
        err.message.contains("additional") || err.message.contains("credential_ref"),
        "got: {}",
        err.message
    );
}

/// Forgejo #21: `config` is optional.
#[test]
fn accepts_a_channel_instance_without_config() {
    let v = json!({"id":"http-noconf","type":"http"});
    assert!(validate(SchemaKind::ManifestChannelInstance, &v).is_ok());
}

/// Forgejo #5: `ceiling_role` is an optional non-empty role name.
#[test]
fn accepts_a_channel_instance_ceiling_role_and_rejects_an_empty_one() {
    let ok = json!({"id":"http-c","type":"http","ceiling_role":"some-role"});
    assert!(validate(SchemaKind::ManifestChannelInstance, &ok).is_ok());
    let empty = json!({"id":"http-c","type":"http","ceiling_role":""});
    assert!(validate(SchemaKind::ManifestChannelInstance, &empty).is_err());
    let non_string = json!({"id":"http-c","type":"http","ceiling_role":7});
    assert!(validate(SchemaKind::ManifestChannelInstance, &non_string).is_err());
}

/// Spec 2026-10-20 §3.1: `system_prompt` is an optional non-empty string.
#[test]
fn accepts_a_channel_instance_system_prompt_and_rejects_an_empty_or_non_string_one() {
    let ok = json!({"id":"http-s","type":"http","system_prompt":"be brief"});
    assert!(validate(SchemaKind::ManifestChannelInstance, &ok).is_ok());
    let empty = json!({"id":"http-s","type":"http","system_prompt":""});
    assert!(validate(SchemaKind::ManifestChannelInstance, &empty).is_err());
    let non_string = json!({"id":"http-s","type":"http","system_prompt":7});
    assert!(validate(SchemaKind::ManifestChannelInstance, &non_string).is_err());
}

/// Data governance spec 6.1: `conversation_retention_days` is an optional integer in `0..=3650`.
#[test]
fn accepts_a_channel_instance_conversation_retention_days_in_range_only() {
    for n in [0, 1, 3650] {
        let ok = json!({"id":"http-r","type":"http","conversation_retention_days":n});
        assert!(validate(SchemaKind::ManifestChannelInstance, &ok).is_ok(), "{n}");
    }
    for bad in [json!(-1), json!(3651), json!("30"), json!(1.5), json!(null)] {
        let v = json!({"id":"http-r","type":"http","conversation_retention_days":bad});
        assert!(validate(SchemaKind::ManifestChannelInstance, &v).is_err(), "{bad}");
    }
}

/// `group_policy` is an optional enum of `dm_only` | `members`.
#[test]
fn channel_instance_group_policy_accepts_only_the_two_values() {
    for ok in ["dm_only", "members"] {
        let v = json!({"id":"http-g","type":"http","group_policy":ok});
        assert!(
            validate(SchemaKind::ManifestChannelInstance, &v).is_ok(),
            "{ok}"
        );
    }
    for bad in ["all", ""] {
        let v = json!({"id":"http-g","type":"http","group_policy":bad});
        assert!(
            validate(SchemaKind::ManifestChannelInstance, &v).is_err(),
            "{bad:?}"
        );
    }
}

/// `output` is an optional closed object of four optional keys with enum / boolean values.
#[test]
fn channel_instance_output_is_a_closed_object_of_enums() {
    let good = [
        json!({}),
        json!({"reply_max":"final","reply_default":"summary","tool_activity_max":"detail","detail_in_groups":true}),
        json!({"thinking_max":"stream","thinking_in_groups":true}),
        json!({"tool_activity_max":"none"}),
        json!({"activity_detail":true,"activity_members":false}),
    ];
    for out in good {
        let v = json!({"id":"http-o","type":"http","output":out});
        assert!(validate(SchemaKind::ManifestChannelInstance, &v).is_ok(), "{out}");
    }
    let bad = [
        json!({"reply_max":"all"}),
        json!({"reply_default":""}),
        json!({"tool_activity_max":"full"}),
        json!({"detail_in_groups":"yes"}),
        json!({"thinking_max":"all"}),
        json!({"thinking_in_groups":"yes"}),
        json!({"activity_detail":"yes"}),
        json!({"activity_members":1}),
        json!({"unknown":1}),
        json!("narrated"),
    ];
    for out in bad {
        let v = json!({"id":"http-o","type":"http","output":out});
        assert!(validate(SchemaKind::ManifestChannelInstance, &v).is_err(), "{out}");
    }
}

/// Forgejo #18/#20: a channel manifest needs neither `features` nor `image`.
#[test]
fn accepts_a_channel_manifest_without_features_or_image() {
    let v = json!({"type":"slack","credential_mode":"brokered","verification":"none",
                   "allowed_entries":[]});
    assert!(validate(SchemaKind::ManifestChannel, &v).is_ok());
}

/// Forgejo #18/#19: all feature fields optional, `max_message_bytes: 0`
/// ("no limit") accepted, `consulted_links`/`redaction` expressible.
#[test]
fn accepts_partial_features_with_zero_max_message_bytes_and_the_newer_flags() {
    let v = json!({"type":"slack","credential_mode":"brokered","verification":"none",
                   "allowed_entries":[],
                   "features":{"max_message_bytes":0,"consulted_links":true,"redaction":false}});
    assert!(validate(SchemaKind::ManifestChannel, &v).is_ok());
    let empty = json!({"type":"slack","credential_mode":"brokered","verification":"none",
                       "allowed_entries":[],"features":{}});
    assert!(validate(SchemaKind::ManifestChannel, &empty).is_ok());
    let negative = json!({"type":"slack","credential_mode":"brokered","verification":"none",
                          "allowed_entries":[],"features":{"max_message_bytes":-1}});
    assert!(validate(SchemaKind::ManifestChannel, &negative).is_err());
    let unknown = json!({"type":"slack","credential_mode":"brokered","verification":"none",
                         "allowed_entries":[],"features":{"telepathy":true}});
    assert!(validate(SchemaKind::ManifestChannel, &unknown).is_err());
}

/// #159: `presence` is a Features flag on the wire (`channel.proto` field 8) and must be declarable in a manifest.
#[test]
fn accepts_presence_as_a_boolean_feature_and_rejects_other_types() {
    let ok = json!({"type":"slack","credential_mode":"brokered","verification":"none",
                    "allowed_entries":[],"features":{"presence":true}});
    assert!(validate(SchemaKind::ManifestChannel, &ok).is_ok());
    let bad = json!({"type":"slack","credential_mode":"brokered","verification":"none",
                     "allowed_entries":[],"features":{"presence":"yes"}});
    assert!(validate(SchemaKind::ManifestChannel, &bad).is_err());
}

/// Forgejo #20: when `image` IS present its digest-pin shape is still enforced.
#[test]
fn a_channel_manifest_image_present_must_still_be_digest_pinned() {
    let bad = json!({"type":"slack","image":"ghcr.io/x:latest","credential_mode":"brokered",
                     "verification":"none","allowed_entries":[]});
    assert!(validate(SchemaKind::ManifestChannel, &bad).is_err());
    let good = json!({"type":"slack","image":"ghcr.io/x@sha256:".to_string() + &"0".repeat(64),
                      "credential_mode":"brokered","verification":"none","allowed_entries":[]});
    assert!(validate(SchemaKind::ManifestChannel, &good).is_ok());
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

// --- signed_webhook: manifest-channel.schema.json -------------------------

fn base_channel_manifest(verification: &str) -> serde_json::Value {
    json!({"type":"slack","image":"ghcr.io/x@sha256:".to_string() + &"0".repeat(64),
           "credential_mode":"local","verification":verification,"allowed_entries":[],
           "features":{"streaming":false,"attachments":false,"threads":true,
                       "reactions":false,"max_message_bytes":65536}})
}

fn slack_shaped_verification_config() -> serde_json::Value {
    json!({
        "signature_header": "x-slack-signature",
        "signature_prefix": "v0=",
        "timestamp_header": "x-slack-request-timestamp",
        "basestring_template": "v0:{timestamp}:{body}",
        "max_skew_secs": 300,
        "identity": { "subject_pointer": "/event/user", "namespace_pointer": "/team_id" },
        "text_pointer": "/event/text",
        "conversation_pointer": "/event/channel",
        "thread_pointer": "/event/thread_ts",
        "guards": {
            "require_equals": [{ "pointer": "/type", "value": "event_callback" }],
            "require_present": ["/event/user", "/event/text"],
            "require_absent": ["/event/bot_id"]
        }
    })
}

#[test]
fn signed_webhook_manifest_requires_verification_config() {
    let bad = base_channel_manifest("signed_webhook");
    assert!(validate(SchemaKind::ManifestChannel, &bad).is_err());
}

#[test]
fn a_complete_signed_webhook_verification_config_validates() {
    // Positive control for the test above: a full, Slack-shaped
    // verification_config is accepted.
    let mut good = base_channel_manifest("signed_webhook");
    good["verification_config"] = slack_shaped_verification_config();
    assert!(validate(SchemaKind::ManifestChannel, &good).is_ok());
}

#[test]
fn a_non_signed_webhook_manifest_rejects_verification_config() {
    // The else-branch of the top-level if/then/else: verification_config is
    // forbidden (not merely optional) whenever verification != signed_webhook.
    let mut bad = base_channel_manifest("none");
    bad["verification_config"] = json!({ "signature_header": "x" });
    assert!(validate(SchemaKind::ManifestChannel, &bad).is_err());
}

#[test]
fn a_verification_config_with_an_unknown_key_is_rejected() {
    let mut bad = base_channel_manifest("signed_webhook");
    let mut cfg = slack_shaped_verification_config();
    cfg["unexpected_extra_field"] = json!("nope");
    bad["verification_config"] = cfg;
    assert!(validate(SchemaKind::ManifestChannel, &bad).is_err());
}

#[test]
fn a_verification_config_with_max_skew_secs_over_900_is_rejected() {
    let mut bad = base_channel_manifest("signed_webhook");
    let mut cfg = slack_shaped_verification_config();
    cfg["max_skew_secs"] = json!(901);
    bad["verification_config"] = cfg;
    assert!(validate(SchemaKind::ManifestChannel, &bad).is_err());
}

#[test]
fn a_verification_config_with_max_skew_secs_at_900_is_accepted() {
    // Positive control for the boundary rejection above: 900 is the max,
    // inclusive.
    let mut good = base_channel_manifest("signed_webhook");
    let mut cfg = slack_shaped_verification_config();
    cfg["max_skew_secs"] = json!(900);
    good["verification_config"] = cfg;
    assert!(validate(SchemaKind::ManifestChannel, &good).is_ok());
}

#[test]
fn a_verification_config_with_max_skew_secs_at_zero_is_rejected() {
    let mut bad = base_channel_manifest("signed_webhook");
    let mut cfg = slack_shaped_verification_config();
    cfg["max_skew_secs"] = json!(0);
    bad["verification_config"] = cfg;
    assert!(validate(SchemaKind::ManifestChannel, &bad).is_err());
}

#[test]
fn a_verification_config_missing_the_required_identity_pointer_is_rejected() {
    let mut bad = base_channel_manifest("signed_webhook");
    let mut cfg = slack_shaped_verification_config();
    cfg.as_object_mut().unwrap().remove("identity");
    bad["verification_config"] = cfg;
    assert!(validate(SchemaKind::ManifestChannel, &bad).is_err());
}

#[test]
fn a_verification_config_with_a_pointer_not_starting_with_a_slash_is_rejected() {
    let mut bad = base_channel_manifest("signed_webhook");
    let mut cfg = slack_shaped_verification_config();
    cfg["text_pointer"] = json!("event/text"); // missing leading '/'
    bad["verification_config"] = cfg;
    assert!(validate(SchemaKind::ManifestChannel, &bad).is_err());
}

// --- signed_webhook: manifest-channel-instance.schema.json -----------------

#[test]
fn a_channel_instance_with_both_verification_credential_and_namespace_validates() {
    let v = json!({"id":"slack-prod","type":"slack","config":{},
                   "verification_credential":"slack-prod-signing-secret",
                   "verification_namespace":"T0123456"});
    assert!(validate(SchemaKind::ManifestChannelInstance, &v).is_ok());
}

#[test]
fn a_channel_instance_with_only_verification_credential_still_validates_at_the_schema_level() {
    // The cross-table "both required iff signed_webhook" rule is the admin
    // route's job (Task 4), not this schema's -- at the schema level both
    // new properties are independently optional.
    let v = json!({"id":"slack-prod","type":"slack","config":{},
                   "verification_credential":"slack-prod-signing-secret"});
    assert!(validate(SchemaKind::ManifestChannelInstance, &v).is_ok());
}

#[test]
fn a_channel_instance_with_only_verification_namespace_still_validates_at_the_schema_level() {
    let v = json!({"id":"slack-prod","type":"slack","config":{},
                   "verification_namespace":"T0123456"});
    assert!(validate(SchemaKind::ManifestChannelInstance, &v).is_ok());
}

#[test]
fn a_channel_instance_with_an_empty_verification_credential_is_rejected() {
    let v = json!({"id":"slack-prod","type":"slack","config":{},
                   "verification_credential":""});
    assert!(validate(SchemaKind::ManifestChannelInstance, &v).is_err());
}

// --- signed_webhook: catalog.schema.json's 4th (Verify) oneOf arm ----------

#[test]
fn accepts_a_valid_verify_catalog_entry() {
    let v = json!({"entries":[{"id":"slack-prod-signing-secret","algorithm":"hmac_sha256",
                               "credential_ref":{"kind":"Secret","name":"slack-prod","key":"signing-secret"}}]});
    assert!(validate(SchemaKind::Catalog, &v).is_ok());
}

#[test]
fn rejects_a_verify_entry_with_an_unsupported_algorithm() {
    let v = json!({"entries":[{"id":"slack-prod-signing-secret","algorithm":"md5",
                               "credential_ref":{"kind":"Secret","name":"slack-prod","key":"signing-secret"}}]});
    assert!(validate(SchemaKind::Catalog, &v).is_err());
}

#[test]
fn rejects_a_verify_entry_missing_credential_ref() {
    let v = json!({"entries":[{"id":"slack-prod-signing-secret","algorithm":"hmac_sha256"}]});
    assert!(validate(SchemaKind::Catalog, &v).is_err());
}

#[test]
fn rejects_a_verify_entry_carrying_a_destination_field() {
    // A Verify entry has no upstream to dial -- it must match no other
    // oneOf branch, so a stray `host`/`port` (or any other destination
    // field) must be rejected, not silently accepted and ignored.
    let v = json!({"entries":[{"id":"slack-prod-signing-secret","algorithm":"hmac_sha256",
                               "credential_ref":{"kind":"Secret","name":"slack-prod","key":"signing-secret"},
                               "host":"example.com","port":443}]});
    assert!(validate(SchemaKind::Catalog, &v).is_err());
}

// --- public egress: catalog.schema.json's 5th (public) oneOf arm ------------

fn public_entry(public: serde_json::Value) -> serde_json::Value {
    json!({"entries":[{"id":"web-public","public":public}]})
}

#[test]
fn accepts_public_entries_in_each_documented_shape() {
    for public in [
        json!({"hosts":["*.example.org","exact.name"]}),
        json!({"hosts":["example.org"],"ports":[443,8443]}),
        json!({"any_public":true}),
        json!({"hosts":["example.org"],"allow_private_cidrs":["192.168.58.13/32"]}),
    ] {
        assert!(
            validate(SchemaKind::Catalog, &public_entry(public.clone())).is_ok(),
            "{public}"
        );
    }
    // base_url_envs is the one shared field (F8).
    let v = json!({"entries":[{"id":"web-public","public":{"hosts":["example.org"]},
                               "base_url_envs":{"WEB_BASE_URL":"http://broker/web-public"}}]});
    assert!(validate(SchemaKind::Catalog, &v).is_ok());
}

#[test]
fn rejects_public_entries_with_a_foreign_field_or_a_bad_member() {
    let base = || json!({"id":"web-public","public":{"hosts":["example.org"]}});
    for (key, value) in [
        (
            "credential_ref",
            json!({"kind":"Secret","name":"s","key":"k"}),
        ),
        ("scheme", json!("https")),
        ("position", json!("header")),
        ("websocket", json!(true)),
        ("host", json!("example.org")),
        ("cidr", json!("10.0.0.0/8")),
        ("auth_required", json!(false)),
    ] {
        let mut entry = base();
        entry[key] = value;
        assert!(
            validate(SchemaKind::Catalog, &json!({"entries":[entry]})).is_err(),
            "{key}"
        );
    }
    for public in [
        json!({"hosts":["example.org"],"unknown":1}),
        json!({"hosts":["example.org"],"ports":[0]}),
        json!({"hosts":["example.org"],"ports":[65536]}),
        json!({"hosts":["example.org"],"ports":[]}),
        json!({"hosts":[""]}),
        json!({"hosts":["example.org"],"allow_private_cidrs":["not-a-cidr"]}),
        json!({"hosts":["example.org"],"any_public":"yes"}),
    ] {
        assert!(
            validate(SchemaKind::Catalog, &public_entry(public.clone())).is_err(),
            "{public}"
        );
    }
    // Control: the same base entry, untouched, is valid.
    assert!(validate(SchemaKind::Catalog, &json!({"entries":[base()]})).is_ok());
}

#[test]
fn a_public_entry_cannot_also_carry_another_arms_destination() {
    let v = json!({"entries":[{"id":"x","public":{"hosts":["example.org"]},"tunnel_host":"t","tunnel_port":9}]});
    assert!(validate(SchemaKind::Catalog, &v).is_err());
    let v = json!({"entries":[{"id":"x","public":{"hosts":["example.org"]},"algorithm":"hmac_sha256",
                               "credential_ref":{"kind":"Secret","name":"s","key":"k"}}]});
    assert!(validate(SchemaKind::Catalog, &v).is_err());
}

// --- tcp entries: catalog.schema.json's 6th (tcp) oneOf arm -------------------

fn tcp_entry(tcp: serde_json::Value) -> serde_json::Value {
    json!({"entries":[{"id":"db-tcp","tcp":tcp}]})
}

#[test]
fn accepts_tcp_entries_in_each_documented_shape() {
    for tcp in [
        json!({"hosts":["db.corp.test","*.svc.corp.test"],"ports":[5432]}),
        json!({"cidrs":["198.51.100.0/24"],"ports":[22,2222]}),
        json!({"hosts":["db.corp.test"],"cidrs":["198.51.100.7/32"],"ports":[25]}),
    ] {
        assert!(
            validate(SchemaKind::Catalog, &tcp_entry(tcp.clone())).is_ok(),
            "{tcp}"
        );
    }
}

#[test]
fn rejects_tcp_entries_with_a_foreign_field_or_a_bad_member() {
    let base = || json!({"id":"db-tcp","tcp":{"hosts":["db.corp.test"],"ports":[22]}});
    for (key, value) in [
        (
            "credential_ref",
            json!({"kind":"Secret","name":"s","key":"k"}),
        ),
        ("scheme", json!("https")),
        ("position", json!("header")),
        ("websocket", json!(true)),
        ("base_url_envs", json!({})),
        ("host", json!("db.corp.test")),
        ("public", json!({"hosts":["example.org"]})),
        ("tunnel_host", json!("t")),
    ] {
        let mut entry = base();
        entry[key] = value;
        assert!(
            validate(SchemaKind::Catalog, &json!({"entries":[entry]})).is_err(),
            "{key}"
        );
    }
    for tcp in [
        json!({"hosts":["db.corp.test"]}), // ports are required, no default
        json!({"hosts":["db.corp.test"],"ports":[]}),
        json!({"hosts":["db.corp.test"],"ports":[0]}),
        json!({"hosts":["db.corp.test"],"ports":[65536]}),
        json!({"hosts":["db.corp.test"],"ports":[22],"unknown":1}),
        json!({"hosts":[""],"ports":[22]}),
        json!({"cidrs":["not-a-cidr"],"ports":[22]}),
        json!({"cidrs":[5],"ports":[22]}),
        json!({"cidrs":["10.0.0.0/33"],"ports":[22]}), // prefix length is 0-32 in the schema itself
        json!({"cidrs":["10.0.0.0/099"],"ports":[22]}),
        json!({"hosts":["db.corp.test"],"ports":[22],"any_public":true}),
    ] {
        assert!(
            validate(SchemaKind::Catalog, &tcp_entry(tcp.clone())).is_err(),
            "{tcp}"
        );
    }
    // Control: the same base entry, untouched, is valid, and so are the prefix-length bounds 0 and 32.
    assert!(validate(SchemaKind::Catalog, &json!({"entries":[base()]})).is_ok());
    for ok in ["0.0.0.0/0", "10.0.0.0/32", "10.0.0.0/8"] {
        assert!(
            validate(
                SchemaKind::Catalog,
                &tcp_entry(json!({"cidrs":[ok],"ports":[22]}))
            )
            .is_ok(),
            "{ok}"
        );
    }
}

const DIGEST_IMAGE: &str =
    "ghcr.io/x@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn tool_with(identity_claims: serde_json::Value) -> serde_json::Value {
    json!({"name":"t","image":DIGEST_IMAGE,"description":"d","args_json_schema":{},
           "credentials":[],"timeout_seconds":30,"needs_workspace":false,
           "identity_claims": identity_claims})
}

fn capability_with(identity_claims: serde_json::Value) -> serde_json::Value {
    json!({"name":"c","image":DIGEST_IMAGE,"endpoint":"http://c:8080/mcp","credentials":[],
           "hooks":["kubeclaw/on_turn_pre"], "identity_claims": identity_claims})
}

#[test]
fn identity_claims_valid_shapes_are_accepted_on_tools_and_capabilities() {
    for ok in [
        json!({}),
        json!({"username": true}),
        json!({"username": true, "email": false, "groups": true}),
        json!({"groups": false}),
        json!({"groups": {"prefixes": ["team-"]}}),
        json!({"groups": {"sources": ["local", "oidc:*", "oidc:https://idp.example:8443"]}}),
        json!({"groups": {"prefixes": ["a", "b"], "sources": ["local"]}}),
        json!({"conversation_kind": true}),
        json!({"username": true, "conversation_kind": false}),
    ] {
        assert!(
            validate(SchemaKind::ManifestTool, &tool_with(ok.clone())).is_ok(),
            "tool {ok}"
        );
        assert!(
            validate(SchemaKind::ManifestCapability, &capability_with(ok.clone())).is_ok(),
            "capability {ok}"
        );
    }
}

#[test]
fn identity_claims_invalid_shapes_are_refused_each_with_the_positive_control_above() {
    for (bad, why) in [
        (json!({"displayname": true}), "unknown claim"),
        (json!({"status": true}), "status is not declarable"),
        (json!({"username": "yes"}), "wrong type"),
        (json!({"conversation_kind": "yes"}), "wrong type"),
        (json!({"groups": "all"}), "groups must be bool or object"),
        (json!({"groups": {"prefixes": []}}), "minItems 1"),
        (json!({"groups": {"prefixes": ["a", "a"]}}), "uniqueItems"),
        (json!({"groups": {"prefixes": [""]}}), "minLength 1"),
        (
            json!({"groups": {"prefixes": ["x".repeat(129)]}}),
            "maxLength 128",
        ),
        (json!({"groups": {"sources": []}}), "minItems 1"),
        (json!({"groups": {"sources": ["ldap"]}}), "source pattern"),
        (
            json!({"groups": {"sources": ["oidc:"]}}),
            "oidc: needs an issuer",
        ),
        (json!({"groups": {"extra": 1}}), "unknown groups key"),
    ] {
        assert!(
            validate(SchemaKind::ManifestTool, &tool_with(bad.clone())).is_err(),
            "tool: {why}: {bad}"
        );
        assert!(
            validate(
                SchemaKind::ManifestCapability,
                &capability_with(bad.clone())
            )
            .is_err(),
            "capability: {why}: {bad}"
        );
    }
}

#[test]
fn accepts_annotations_and_a_resource_link() {
    let v = json!({"content":[
        {"type":"text","text":"hi","annotations":{"audience":["user","assistant"],"priority":0.5}},
        {"type":"image","data":"AAAA","mimeType":"image/png","annotations":{"audience":["user"]}},
        {"type":"resource_link","uri":"https://example.com/x","title":"X"}
    ],"isError":false});
    assert!(validate(SchemaKind::ToolResult, &v).is_ok());
}

#[test]
fn rejects_an_unknown_audience_item_and_a_resource_link_without_uri() {
    let bad_audience = json!({"content":[
        {"type":"text","text":"hi","annotations":{"audience":["everyone"]}}]});
    assert!(validate(SchemaKind::ToolResult, &bad_audience).is_err());
    let no_uri = json!({"content":[{"type":"resource_link","title":"X"}]});
    assert!(validate(SchemaKind::ToolResult, &no_uri).is_err());
    // Positive control: the same shapes, corrected, are valid.
    let ok = json!({"content":[
        {"type":"text","text":"hi","annotations":{"audience":["user"]}},
        {"type":"resource_link","uri":"https://example.com/x"}]});
    assert!(validate(SchemaKind::ToolResult, &ok).is_ok());
}

#[test]
fn uses_embeddings_and_chat_are_booleans_on_tools_and_capabilities_and_unknown_uses_keys_stay_refused(
) {
    for (kind, base) in [
        (SchemaKind::ManifestTool, tool_with(json!({}))),
        (SchemaKind::ManifestCapability, capability_with(json!({}))),
    ] {
        let with = |uses: serde_json::Value| {
            let mut m = base.clone();
            m["uses"] = uses;
            m
        };
        for ok in [
            json!({"embeddings": true}),
            json!({"chat": true}),
            json!({"embeddings": true, "chat": true}),
            json!({"llm": true, "capabilities": ["echo"]}),
        ] {
            assert!(validate(kind, &with(ok.clone())).is_ok(), "{kind:?} {ok}");
        }
        for bad in [
            json!({"embeddings": "yes"}),
            json!({"chat": "yes"}),
            json!({"image_generation": true}),
        ] {
            assert!(
                validate(kind, &with(bad.clone())).is_err(),
                "{kind:?} {bad}"
            );
        }
    }
}

#[test]
fn a_tool_manifest_with_task_budget_is_refused() {
    let with = |m: serde_json::Value, uses: serde_json::Value| {
        let mut m = m;
        m["uses"] = uses;
        m
    };
    let budget = json!({"task_budget": {"tokens": 5}});
    assert!(validate(SchemaKind::ManifestCapability, &with(capability_with(json!({})), budget.clone())).is_ok());
    assert!(validate(SchemaKind::ManifestTool, &with(tool_with(json!({})), budget)).is_err());
    for bad in [
        json!({}),
        json!({"tokens": 0}),
        json!({"tokens": 1_000_000_000_001u64}),
        json!({"cost_microusd": 1.5}),
        json!({"tokens": "5"}),
        json!({"tokens": 5, "other": 1}),
        json!({"tokens": null}),
    ] {
        assert!(
            validate(SchemaKind::ManifestCapability, &with(capability_with(json!({})), json!({"task_budget": bad.clone()}))).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn a_tool_manifest_with_nested_calls_per_task_is_refused() {
    let with = |m: serde_json::Value, uses: serde_json::Value| {
        let mut m = m;
        m["uses"] = uses;
        m
    };
    for ok in [json!(1), json!(100000)] {
        let u = json!({"nested_calls_per_task": ok});
        assert!(validate(SchemaKind::ManifestCapability, &with(capability_with(json!({})), u.clone())).is_ok(), "{u}");
    }
    let n = json!({"nested_calls_per_task": 5});
    assert!(validate(SchemaKind::ManifestTool, &with(tool_with(json!({})), n)).is_err());
    for bad in [json!(0), json!(100001), json!(1.5), json!("5"), json!(null), json!(-1)] {
        let u = json!({"nested_calls_per_task": bad.clone()});
        assert!(validate(SchemaKind::ManifestCapability, &with(capability_with(json!({})), u)).is_err(), "{bad}");
    }
}

#[test]
fn uses_notices_is_a_boolean_on_capabilities_only() {
    let with = |m: serde_json::Value, uses: serde_json::Value| {
        let mut m = m;
        m["uses"] = uses;
        m
    };
    for ok in [json!({"notices": true}), json!({"notices": false, "chat": true})] {
        assert!(validate(SchemaKind::ManifestCapability, &with(capability_with(json!({})), ok.clone())).is_ok(), "{ok}");
    }
    assert!(validate(SchemaKind::ManifestCapability, &with(capability_with(json!({})), json!({"notices": "yes"}))).is_err());
    assert!(
        validate(SchemaKind::ManifestTool, &with(tool_with(json!({})), json!({"notices": true}))).is_err(),
        "uses.notices is refused on a tool manifest"
    );
    assert!(
        validate(SchemaKind::ManifestTool, &with(tool_with(json!({})), json!({"chat": true}))).is_ok(),
        "positive control: the same tool with uses.chat is valid"
    );
}

#[test]
fn uses_exports_is_a_boolean_on_capabilities_only() {
    let with = |m: serde_json::Value, uses: serde_json::Value| {
        let mut m = m;
        m["uses"] = uses;
        m
    };
    for ok in [json!({"exports": true}), json!({"exports": false, "tasks": true})] {
        assert!(validate(SchemaKind::ManifestCapability, &with(capability_with(json!({})), ok.clone())).is_ok(), "{ok}");
    }
    assert!(validate(SchemaKind::ManifestCapability, &with(capability_with(json!({})), json!({"exports": "yes"}))).is_err());
    assert!(
        validate(SchemaKind::ManifestTool, &with(tool_with(json!({})), json!({"exports": true}))).is_err(),
        "uses.exports is refused on a tool manifest"
    );
}

#[test]
fn uses_tasks_is_a_boolean_on_capabilities_only() {
    let with = |m: serde_json::Value, uses: serde_json::Value| {
        let mut m = m;
        m["uses"] = uses;
        m
    };
    for ok in [
        json!({"tasks": true}),
        json!({"tasks": false, "chat": true}),
        json!({"tasks": true, "llm": true}),
    ] {
        assert!(
            validate(
                SchemaKind::ManifestCapability,
                &with(capability_with(json!({})), ok.clone())
            )
            .is_ok(),
            "{ok}"
        );
    }
    assert!(validate(
        SchemaKind::ManifestCapability,
        &with(capability_with(json!({})), json!({"tasks": "yes"}))
    )
    .is_err());
    // A TOOL cannot report tasks (G5c owns Jobs): the tool schema keeps additionalProperties: false.
    assert!(
        validate(SchemaKind::ManifestTool, &with(tool_with(json!({})), json!({"tasks": true}))).is_err(),
        "uses.tasks is refused on a tool manifest (positive control: the same tool with uses.chat is valid)"
    );
    assert!(validate(
        SchemaKind::ManifestTool,
        &with(tool_with(json!({})), json!({"chat": true}))
    )
    .is_ok());
}

#[test]
fn uses_agents_is_a_bounded_list_of_profile_names_on_capabilities_only() {
    let with = |m: serde_json::Value, uses: serde_json::Value| {
        let mut m = m;
        m["uses"] = uses;
        m
    };
    let cap = |u: serde_json::Value| validate(SchemaKind::ManifestCapability, &with(capability_with(json!({})), u));
    assert!(cap(json!({"agents": []})).is_ok());
    assert!(cap(json!({"agents": ["general", "research_agent"], "chat": true})).is_ok());
    let twenty: Vec<String> = (0..20).map(|i| format!("p{i}")).collect();
    assert!(cap(json!({"agents": twenty})).is_ok(), "20 is the limit");
    let twenty_one: Vec<String> = (0..21).map(|i| format!("p{i}")).collect();
    assert!(cap(json!({"agents": twenty_one})).is_err());
    assert!(cap(json!({"agents": ["a", "a"]})).is_err(), "duplicates");
    for bad in ["A", "a-b", "_a", "a__b", ""] {
        assert!(cap(json!({"agents": [bad]})).is_err(), "{bad:?}");
    }
    assert!(cap(json!({"agents": "general"})).is_err());
    assert!(
        validate(SchemaKind::ManifestTool, &with(tool_with(json!({})), json!({"agents": ["general"]}))).is_err(),
        "uses.agents is refused on a tool manifest"
    );
}

#[test]
fn uses_agents_accepts_object_form() {
    let with = |m: serde_json::Value, uses: serde_json::Value| {
        let mut m = m;
        m["uses"] = uses;
        m
    };
    let cap = |a: serde_json::Value| validate(SchemaKind::ManifestCapability, &with(capability_with(json!({})), json!({"agents": a})));
    let obj = |tools: serde_json::Value| json!({"profile": "general", "tools": tools});
    assert!(cap(json!([obj(json!(["echo__*", "http_get"]))])).is_ok());
    assert!(cap(json!(["a", obj(json!(["*", "kubeclaw/run_agent"]))])).is_ok(), "mixed");
    assert!(cap(json!([obj(json!(["kubeclaw/sandbox_exec"]))])).is_ok(), "the sandbox tool by its exact name");
    assert!(cap(json!([obj(json!(["kubeclaw/start_agent"]))])).is_err(), "no other kubeclaw/ name");
    assert!(cap(json!([obj(json!(["kubeclaw/sandbox_exec2"]))])).is_err());
    assert!(cap(json!([obj(json!([]))])).is_err(), "empty tools");
    let sixty_four: Vec<String> = (0..64).map(|i| format!("t{i}")).collect();
    assert!(cap(json!([obj(json!(sixty_four))])).is_ok(), "64 is the limit");
    let sixty_five: Vec<String> = (0..65).map(|i| format!("t{i}")).collect();
    assert!(cap(json!([obj(json!(sixty_five))])).is_err());
    assert!(cap(json!([obj(json!(["a", "a"]))])).is_err(), "duplicate tools");
    assert!(cap(json!([{"profile": "general", "tools": ["a"], "extra": 1}])).is_err());
    assert!(cap(json!([{"profile": "general"}])).is_err(), "neither tools nor approvals");
    assert!(cap(json!([{"profile": "general", "approvals": true}])).is_ok());
    assert!(cap(json!([{"profile": "general", "tools": ["a"], "approvals": true}])).is_ok());
    assert!(cap(json!([{"profile": "general", "approvals": false}])).is_ok(), "the key is present; validation refuses it");
    assert!(cap(json!([{"profile": "general", "approvals": "yes"}])).is_err());
    assert!(cap(json!([{"profile": "general", "scoped": true}])).is_ok());
    assert!(cap(json!([{"profile": "general", "tools": ["a"], "approvals": true, "scoped": true}])).is_ok());
    assert!(cap(json!([{"profile": "general", "scoped": false}])).is_ok(), "the key is present; validation refuses it");
    assert!(cap(json!([{"profile": "general", "scoped": "yes"}])).is_err());
    assert!(cap(json!([{"profile": "general", "tools": ["a"], "scoped": null}])).is_err());
    assert!(cap(json!([{"profile": "general", "tools": ["a"], "approvals": null}])).is_err());
    assert!(cap(json!([{"tools": ["a"]}])).is_err());
    assert!(cap(json!([obj(json!(["a b"]))])).is_err(), "bad item");
    assert!(cap(json!([{"profile": "A", "tools": ["a"]}])).is_err(), "bad profile");
    assert!(
        validate(SchemaKind::ManifestTool, &with(tool_with(json!({})), json!({"agents": [obj(json!(["a"]))]}))).is_err(),
        "the object form is refused on a tool manifest"
    );
    assert!(
        validate(SchemaKind::ManifestTool, &with(tool_with(json!({})), json!({"agents": [{"profile": "general", "approvals": true}]}))).is_err(),
        "the approvals form is refused on a tool manifest"
    );
}

#[test]
fn uses_capabilities_is_capped_at_32_on_both_manifest_kinds() {
    let with = |m: serde_json::Value, n: usize| {
        let mut m = m;
        let names: Vec<String> = (0..n).map(|i| format!("c{i}")).collect();
        m["uses"] = json!({"capabilities": names});
        m
    };
    for (kind, base) in [
        (SchemaKind::ManifestCapability, capability_with(json!({}))),
        (SchemaKind::ManifestTool, tool_with(json!({}))),
    ] {
        assert!(validate(kind, &with(base.clone(), 32)).is_ok(), "32 is the limit: {kind:?}");
        assert!(validate(kind, &with(base, 33)).is_err(), "33 is refused: {kind:?}");
    }
}

fn bg_tool_with(extra: serde_json::Value) -> serde_json::Value {
    let mut v = json!({"name":"scan_site","image":"ghcr.io/x@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                       "description":"d","args_json_schema":{},"credentials":[],
                       "timeout_seconds":30,"needs_workspace":false});
    v.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    v
}

#[test]
fn the_background_declaration_accepts_exactly_one_integer_deadline_in_range() {
    // Positive control: a manifest without `background` still validates.
    assert!(validate(SchemaKind::ManifestTool, &bg_tool_with(json!({}))).is_ok());
    for ok in [1, 14400, 604800] {
        let v = bg_tool_with(json!({"background": {"deadline_seconds": ok}}));
        assert!(validate(SchemaKind::ManifestTool, &v).is_ok(), "{ok}");
    }
    // `60.0` is deliberately NOT here: JSON Schema "integer" accepts a zero-fraction float; serde's u32 refuses it later
    // (assert that as a 400 at the route level in admin_registry.rs if wanted).
    for bad in [
        json!({"background": {"deadline_seconds": 0}}),
        json!({"background": {"deadline_seconds": 604801}}),
        json!({"background": {"deadline_seconds": -1}}),
        json!({"background": {"deadline_seconds": "60"}}),
        json!({"background": {"deadline_seconds": null}}),
        json!({"background": {}}),
        json!({"background": {"deadline_seconds": 60, "extra": 1}}),
        json!({"background": true}),
        json!({"background": null}),
    ] {
        assert!(
            validate(SchemaKind::ManifestTool, &bg_tool_with(bad.clone())).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn the_background_declaration_accepts_an_optional_boolean_reporting_and_nothing_else_new() {
    for ok in [
        json!({"deadline_seconds": 60, "reporting": true}),
        json!({"deadline_seconds": 60, "reporting": false}),
        json!({"deadline_seconds": 60}),
    ] {
        assert!(validate(SchemaKind::ManifestTool, &bg_tool_with(json!({"background": ok.clone()}))).is_ok(), "{ok}");
    }
    for bad in [
        json!({"reporting": true}),
        json!({"deadline_seconds": 60, "reporting": "yes"}),
        json!({"deadline_seconds": 60, "reporting": null}),
        json!({"deadline_seconds": 60, "reporting": 1}),
        json!({"deadline_seconds": 60, "reporting": true, "extra": 1}),
    ] {
        assert!(
            validate(SchemaKind::ManifestTool, &bg_tool_with(json!({"background": bad.clone()}))).is_err(),
            "{bad}"
        );
    }
    // `reporting` is only expressible inside `background`: a top-level key stays refused.
    assert!(validate(SchemaKind::ManifestTool, &bg_tool_with(json!({"reporting": true}))).is_err());
}

#[test]
fn timeout_seconds_stays_required_for_a_background_tool_and_uses_tasks_stays_impossible() {
    let mut v = bg_tool_with(json!({"background": {"deadline_seconds": 60}}));
    v.as_object_mut().unwrap().remove("timeout_seconds");
    let err = validate(SchemaKind::ManifestTool, &v).unwrap_err();
    assert!(err.message.contains("timeout_seconds"), "{}", err.message);
    // The schema root is still closed: `uses.tasks` is capability-only.
    let v = bg_tool_with(json!({"uses": {"tasks": true}}));
    assert!(validate(SchemaKind::ManifestTool, &v).is_err());
}

// ---------- G6a: capability `workload` ----------

fn capability_with_workload(workload: serde_json::Value) -> serde_json::Value {
    let mut m = capability_with(json!({}));
    m["workload"] = workload;
    m
}

#[test]
fn the_workload_declaration_is_a_strict_dns1123_pair() {
    let ok = |w: serde_json::Value| {
        validate(SchemaKind::ManifestCapability, &capability_with_workload(w)).is_ok()
    };
    assert!(ok(
        json!({"namespace": "acme-docs", "service_account": "docs-index"})
    ));
    assert!(
        ok(json!({"namespace": "a", "service_account": "a.b-c.d"})),
        "a subdomain ServiceAccount name"
    );
    assert!(
        ok(json!({"namespace": "9ns", "service_account": "0"})),
        "labels may start with a digit"
    );
    for (why, w) in [
        ("missing namespace", json!({"service_account": "sa"})),
        ("missing service_account", json!({"namespace": "ns"})),
        (
            "extra key",
            json!({"namespace": "ns", "service_account": "sa", "x": 1}),
        ),
        (
            "uppercase namespace",
            json!({"namespace": "Acme", "service_account": "sa"}),
        ),
        (
            "leading dash namespace",
            json!({"namespace": "-ns", "service_account": "sa"}),
        ),
        (
            "trailing dash namespace",
            json!({"namespace": "ns-", "service_account": "sa"}),
        ),
        (
            "64-char namespace",
            json!({"namespace": "a".repeat(64), "service_account": "sa"}),
        ),
        (
            "colon in namespace",
            json!({"namespace": "a:b", "service_account": "sa"}),
        ),
        (
            "dot in namespace",
            json!({"namespace": "a.b", "service_account": "sa"}),
        ),
        (
            "slash in service_account",
            json!({"namespace": "ns", "service_account": "a/b"}),
        ),
        (
            "254-char service_account",
            json!({"namespace": "ns", "service_account": "a".repeat(254)}),
        ),
        (
            "empty label in service_account",
            json!({"namespace": "ns", "service_account": "a..b"}),
        ),
        (
            "colon in service_account",
            json!({"namespace": "ns", "service_account": "a:b"}),
        ),
        (
            "trailing newline",
            json!({"namespace": "ns\n", "service_account": "sa"}),
        ),
        ("workload of the wrong type", json!("acme-docs")),
        ("workload null", json!(null)),
    ] {
        assert!(!ok(w.clone()), "{why}: {w}");
    }
    assert!(
        ok(json!({"namespace": "a".repeat(63), "service_account": "a".repeat(253)})),
        "the boundaries themselves are legal"
    );
    // A manifest WITHOUT the field still validates (every legacy row), and the root stays closed.
    assert!(validate(SchemaKind::ManifestCapability, &capability_with(json!({}))).is_ok());
    let mut bad_root = capability_with(json!({}));
    bad_root["workloads"] = json!({});
    assert!(validate(SchemaKind::ManifestCapability, &bad_root).is_err());
}

#[test]
fn user_credentials_is_bounded_to_sixty_four_items_but_repeats_pass_the_schema() {
    let with = |n: usize, distinct: usize| {
        let mut m = capability_with(json!({}));
        m["user_credentials"] = json!((0..n)
            .map(|i| format!("svc-{}", i % distinct))
            .collect::<Vec<_>>());
        validate(SchemaKind::ManifestCapability, &m).is_ok()
    };
    assert!(
        with(17, 16),
        "16 distinct + 1 repeat is the admin layer's call, not the schema's"
    );
    assert!(with(64, 16));
    assert!(!with(65, 16), "65 items rejected");
}

// ---------- G6b: a capability's `credentials` is capped at 16 ----------

fn capability_with_credentials(ids: &[String]) -> serde_json::Value {
    let mut m = capability_with(json!({}));
    m["credentials"] = json!(ids);
    m
}

fn credential_ids(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("cred-{i:02}")).collect()
}

#[test]
fn a_capability_may_declare_at_most_sixteen_credentials() {
    let ok = |ids: &[String]| {
        validate(
            SchemaKind::ManifestCapability,
            &capability_with_credentials(ids),
        )
        .is_ok()
    };
    assert!(ok(&credential_ids(0)));
    assert!(ok(&credential_ids(16)), "16 is the limit and passes");
    let err = validate(
        SchemaKind::ManifestCapability,
        &capability_with_credentials(&credential_ids(17)),
    )
    .expect_err("17 entries are over the cap")
    .to_string();
    assert!(
        err.contains("credentials") && err.contains("16"),
        "the 400 body must name the field and the bound: {err}"
    );
    // The bound counts list ENTRIES, not distinct ids (no `uniqueItems`; the exchange dedupes).
    assert!(
        !ok(&vec!["a".to_string(); 17]),
        "17 copies are over the cap"
    );
    assert!(
        ok(&vec!["a".to_string(); 16]),
        "positive control: 16 copies pass"
    );
    // Tool manifests are untouched by this cycle.
    let mut tool = tool_with(json!({}));
    tool["credentials"] = json!(credential_ids(17));
    assert!(validate(SchemaKind::ManifestTool, &tool).is_ok());
}

#[test]
fn adapter_attested_carries_no_verification_config() {
    let base = |extra: serde_json::Value| {
        let mut v = json!({"type":"device","image":"ghcr.io/x@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                           "credential_mode":"brokered","verification":"adapter_attested","allowed_entries":[],
                           "features":{"streaming":false,"attachments":false,"threads":false,"reactions":false,"max_message_bytes":65536}});
        if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
            o.extend(e.clone());
        }
        v
    };
    assert!(validate(SchemaKind::ManifestChannel, &base(json!({}))).is_ok());
    assert!(
        validate(
            SchemaKind::ManifestChannel,
            &base(json!({"verification_config": {}}))
        )
        .is_err(),
        "the `else` branch forbids verification_config for every scheme but signed_webhook"
    );
    let mut bad = base(json!({}));
    bad["verification"] = json!("ADAPTER_ATTESTED");
    assert!(
        validate(SchemaKind::ManifestChannel, &bad).is_err(),
        "the enum is closed and case-sensitive"
    );
}

// --- secret backends: credential_ref kinds (spec 4.5) ---------------------

/// One catalog per entry arm that carries a credential_ref (Host, Range, Verify), with the given credential_ref.
fn catalogs_with_ref(credential_ref: serde_json::Value) -> Vec<(&'static str, serde_json::Value)> {
    vec![
        (
            "host",
            json!({"entries":[{"id":"up","host":"api.example.com","port":443,"position":"header",
                               "base_url_envs":{}, "credential_ref": credential_ref.clone()}]}),
        ),
        (
            "range",
            json!({"entries":[{"id":"up","cidr":"203.0.113.0/24","ports":[443],"position":"header",
                               "base_url_envs":{}, "credential_ref": credential_ref.clone()}]}),
        ),
        (
            "verify",
            json!({"entries":[{"id":"up","algorithm":"hmac_sha256", "credential_ref": credential_ref}]}),
        ),
    ]
}

#[test]
fn every_credential_ref_arm_accepts_secret_file_k8s_and_vault() {
    for r in [
        json!({"kind":"Secret","name":"n","key":"k"}),
        json!({"kind":"file","name":"n","key":"k"}),
        json!({"kind":"k8s","name":"external-creds","key":"token"}),
        json!({"kind":"vault","path":"kv/team/slack","field":"signing"}),
    ] {
        for (arm, v) in catalogs_with_ref(r.clone()) {
            assert!(validate(SchemaKind::Catalog, &v).is_ok(), "{arm} {r}");
        }
    }
}

#[test]
fn every_credential_ref_arm_rejects_an_unknown_kind_and_cross_shaped_refs() {
    for r in [
        json!({"kind":"aws","name":"n","key":"k"}),
        json!({"kind":"secret","name":"n","key":"k"}),
        // vault needs path+field, not name+key
        json!({"kind":"vault","name":"n","key":"k"}),
        // k8s/file/Secret need name+key, not path+field
        json!({"kind":"k8s","path":"kv/a","field":"f"}),
        json!({"kind":"Secret","path":"kv/a","field":"f"}),
        // no mixing
        json!({"kind":"vault","path":"kv/a","field":"f","name":"n","key":"k"}),
        json!({"kind":"k8s","name":"n","key":"k","field":"f"}),
        // vault path must have a mount and a path, only safe characters
        json!({"kind":"vault","path":"kv","field":"f"}),
        json!({"kind":"vault","path":"/kv/a","field":"f"}),
        json!({"kind":"vault","path":"kv//a","field":"f"}),
        json!({"kind":"vault","path":"kv/a b","field":"f"}),
        json!({"kind":"vault","path":"kv/a","field":""}),
    ] {
        for (arm, v) in catalogs_with_ref(r.clone()) {
            assert!(validate(SchemaKind::Catalog, &v).is_err(), "{arm} {r}");
        }
    }
}

fn cap_with(extra: serde_json::Value) -> serde_json::Value {
    let mut v = json!({"name":"gh","image":"ghcr.io/x@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                       "endpoint":"http://gh:8080/mcp","credentials":[],"hooks":[]});
    for (k, val) in extra.as_object().unwrap() {
        v[k] = val.clone();
    }
    v
}

#[test]
fn a_capability_manifest_may_declare_user_credentials() {
    assert!(
        validate(SchemaKind::ManifestCapability, &cap_with(json!({}))).is_ok(),
        "absent is fine"
    );
    assert!(validate(
        SchemaKind::ManifestCapability,
        &cap_with(json!({"user_credentials": []}))
    )
    .is_ok());
    assert!(validate(
        SchemaKind::ManifestCapability,
        &cap_with(json!({"user_credentials": ["github", "jira"]}))
    )
    .is_ok());
    // Repeats and counts are the admin route's concern (it counts DISTINCT names), not the schema's.
    let many: Vec<String> = (0..20).map(|_| "github".to_string()).collect();
    assert!(validate(
        SchemaKind::ManifestCapability,
        &cap_with(json!({"user_credentials": many}))
    )
    .is_ok());
}

#[test]
fn user_credentials_must_be_an_array_of_strings_and_a_typo_is_refused() {
    for bad in [
        json!("github"),
        json!({"a": 1}),
        json!([1]),
        json!([null]),
        json!([["x"]]),
    ] {
        assert!(validate(
            SchemaKind::ManifestCapability,
            &cap_with(json!({"user_credentials": bad}))
        )
        .is_err());
    }
    assert!(validate(
        SchemaKind::ManifestCapability,
        &cap_with(json!({"user_credential": ["github"]}))
    )
    .is_err());
}

fn cap_named(name: &str) -> serde_json::Value {
    json!({"name": name, "image": DIGEST_IMAGE, "endpoint": "http://c:8080/mcp",
           "credentials": [], "hooks": []})
}

/// #133: names with `__`, a leading or trailing `_`, or over 61 characters are refused.
#[test]
fn capability_name_pattern_and_max_length() {
    for ok in ["echo", "my_cap", "a1_b2", &"a".repeat(61)] {
        assert!(
            validate(SchemaKind::ManifestCapability, &cap_named(ok)).is_ok(),
            "{ok}"
        );
    }
    for bad in ["a__b", "_a", "a_", "A", "a-b", "", &"a".repeat(62)] {
        assert!(
            validate(SchemaKind::ManifestCapability, &cap_named(bad)).is_err(),
            "{bad}"
        );
    }
}

/// #134: each `user_credentials` item follows the service-name pattern.
#[test]
fn user_credentials_items_follow_the_service_name_pattern() {
    let with = |names: serde_json::Value| {
        let mut m = cap_named("c");
        m["user_credentials"] = names;
        m
    };
    assert!(validate(
        SchemaKind::ManifestCapability,
        &with(json!(["github", "jira-2", "0a"]))
    )
    .is_ok());
    for bad in ["-a", "a_b", "A", "a.b", ""] {
        assert!(
            validate(SchemaKind::ManifestCapability, &with(json!([bad]))).is_err(),
            "{bad:?}"
        );
    }
    // maxItems stays a loose outer bound of 64 (the code enforces 16 DISTINCT names).
    let many: Vec<String> = (0..64).map(|i| format!("s{i}")).collect();
    assert!(validate(SchemaKind::ManifestCapability, &with(json!(many))).is_ok());
    let too_many: Vec<String> = (0..65).map(|i| format!("s{i}")).collect();
    assert!(validate(SchemaKind::ManifestCapability, &with(json!(too_many))).is_err());
}

#[test]
fn hook_config_shape_is_checked_by_the_schema_and_semantics_are_left_to_the_admin_route() {
    let ok = |v: serde_json::Value| validate(SchemaKind::ManifestCapability, &cap_with(v)).is_ok();
    assert!(ok(json!({"hook_config": {}})));
    assert!(ok(json!({"hook_config": {
        "kubeclaw.on_turn_pre": {"budget_secs": 1},
        "kubeclaw/on_turn_post": {"budget_secs": 120},
        "kubeclaw.on_attachment": {"mime": ["image/*", "application/pdf"]}
    }})));
    // Semantics per hook kind (budget on a lifecycle hook, mime on a turn hook) are the admin route's concern.
    assert!(ok(
        json!({"hook_config": {"kubeclaw.on_principal_erased": {"budget_secs": 5}}})
    ));
    for bad in [
        json!({"hook_config": []}),
        json!({"hook_config": {"kubeclaw.on_bogus": {}}}),
        json!({"hook_config": {"on_turn_pre": {}}}),
        json!({"hook_config": {"kubeclaw.on_turn_pre": []}}),
        json!({"hook_config": {"kubeclaw.on_turn_pre": {"budget_secs": 0}}}),
        json!({"hook_config": {"kubeclaw.on_turn_pre": {"budget_secs": 121}}}),
        json!({"hook_config": {"kubeclaw.on_turn_pre": {"budget_secs": 1.5}}}),
        json!({"hook_config": {"kubeclaw.on_turn_pre": {"budget_secs": "5"}}}),
        json!({"hook_config": {"kubeclaw.on_turn_pre": {"timeout": 5}}}),
        json!({"hook_config": {"kubeclaw.on_attachment": {"mime": []}}}),
        json!({"hook_config": {"kubeclaw.on_attachment": {"mime": "image/*"}}}),
        json!({"hook_config": {"kubeclaw.on_attachment": {"mime": [1]}}}),
    ] {
        assert!(!ok(bad.clone()), "{bad}");
    }
    // include_text: a boolean (only-on-on_turn_pre/on_turn_post is the admin route's concern).
    assert!(ok(
        json!({"hook_config": {"kubeclaw.on_turn_pre": {"include_text": true}}})
    ));
    assert!(ok(
        json!({"hook_config": {"kubeclaw/on_turn_pre": {"include_text": false}}})
    ));
    for bad in ["yes", "true"] {
        assert!(!ok(
            json!({"hook_config": {"kubeclaw.on_turn_pre": {"include_text": bad}}})
        ));
    }
    assert!(!ok(
        json!({"hook_config": {"kubeclaw.on_turn_pre": {"include_text": 1}}})
    ));
    assert!(!ok(
        json!({"hook_config": {"kubeclaw.on_turn_pre": {"include_text": null}}})
    ));
    let seventeen: Vec<String> = (0..17).map(|i| format!("a/b{i}")).collect();
    assert!(!ok(
        json!({"hook_config": {"kubeclaw.on_attachment": {"mime": seventeen}}})
    ));
    let sixteen: Vec<String> = (0..16).map(|i| format!("a/b{i}")).collect();
    assert!(ok(
        json!({"hook_config": {"kubeclaw.on_attachment": {"mime": sixteen}}})
    ));
}

const SHA: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn att_block() -> serde_json::Value {
    json!({"type":"image","data":"AA==","mimeType":"image/png","index":0,"sha256":SHA,"size":1,"name":"a.png"})
}

#[test]
fn on_attachment_args_accept_a_full_and_a_nameless_block() {
    let mut nameless = att_block();
    nameless.as_object_mut().unwrap().remove("name");
    let audio = json!({"type":"audio","data":"AA==","mimeType":"audio/wav","index":3,"sha256":SHA,"size":0});
    let v = json!({"attachments":[att_block(), nameless, audio]});
    assert!(validate(SchemaKind::HookOnAttachmentArgs, &v).is_ok());
}

#[test]
fn on_attachment_args_reject_drift() {
    let bad = |f: &dyn Fn(&mut serde_json::Value)| {
        let mut b = att_block();
        f(&mut b);
        validate(
            SchemaKind::HookOnAttachmentArgs,
            &json!({"attachments":[b]}),
        )
        .is_err()
    };
    assert!(bad(&|b| {
        b.as_object_mut().unwrap().remove("sha256");
    }));
    assert!(bad(&|b| b["index"] = json!(-1)));
    assert!(bad(&|b| b["size"] = json!(-1)));
    assert!(bad(&|b| b["type"] = json!("video")));
    assert!(bad(&|b| b["sha256"] = json!("AA")));
    assert!(bad(&|b| b["extra"] = json!(1)));
    assert!(
        bad(&|b| b["mimeType"] = json!("audio/wav")),
        "type/mime mismatch"
    );
    // Top level: bare array, empty list, extra key.
    assert!(validate(SchemaKind::HookOnAttachmentArgs, &json!([att_block()])).is_err());
    assert!(validate(SchemaKind::HookOnAttachmentArgs, &json!({"attachments":[]})).is_err());
    assert!(validate(
        SchemaKind::HookOnAttachmentArgs,
        &json!({"attachments":[att_block()],"x":1})
    )
    .is_err());
}

fn large_block() -> serde_json::Value {
    json!({"type":"document","handle":"att_e3b0c44298fc","mimeType":"application/pdf","index":1,"sha256":SHA,"size":6291456,"name":"big.pdf"})
}

#[test]
fn on_attachment_args_accept_data_or_handle_but_never_both_or_neither() {
    let ok = |b: serde_json::Value| validate(SchemaKind::HookOnAttachmentArgs, &json!({"attachments":[b]})).is_ok();
    assert!(ok(att_block()), "an inline item carries data");
    assert!(ok(large_block()), "a large item carries a handle and no data");
    assert!(validate(SchemaKind::HookOnAttachmentArgs, &json!({"attachments":[att_block(), large_block()]})).is_ok(), "mixed list");
    let mut both = large_block();
    both["data"] = json!("AA==");
    assert!(!ok(both), "both");
    let mut neither = att_block();
    neither.as_object_mut().unwrap().remove("data");
    assert!(!ok(neither), "neither");
    for bad in ["att_XYZ", "att_E3B0C44298FC", "att_e3b0c44298f", "att_e3b0c44298fcc", "e3b0c44298fc", ""] {
        let mut b = large_block();
        b["handle"] = json!(bad);
        assert!(!ok(b), "{bad:?}");
    }
    let mut extra = large_block();
    extra["extra"] = json!(1);
    assert!(!ok(extra), "additionalProperties stays false");
    let mut wrong_mime = large_block();
    wrong_mime["mimeType"] = json!("image/png");
    assert!(!ok(wrong_mime), "the type/mime rules still apply to a large item");
}

#[test]
fn manifest_capability_accepts_by_handle_as_a_boolean_only() {
    let ok = |v: serde_json::Value| {
        validate(SchemaKind::ManifestCapability, &cap_with(json!({"hook_config": {"kubeclaw.on_attachment": v}}))).is_ok()
    };
    assert!(ok(json!({"by_handle": true})) && ok(json!({"by_handle": false})));
    for bad in [json!("yes"), json!(1), json!(null), json!([true])] {
        assert!(!ok(json!({"by_handle": bad.clone()})), "{bad}");
    }
}

fn doc_block(mime: &str) -> serde_json::Value {
    json!({"type":"document","data":"AA==","mimeType":mime,"index":0,"sha256":SHA,"size":1,"name":"r.pdf"})
}

#[test]
fn on_attachment_args_accept_document_blocks_with_an_application_or_text_mime() {
    for mime in [
        "application/pdf",
        "application/json",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "text/plain",
        "text/markdown",
        "text/csv",
    ] {
        let v = json!({"attachments":[doc_block(mime), att_block()]});
        assert!(
            validate(SchemaKind::HookOnAttachmentArgs, &v).is_ok(),
            "{mime}"
        );
    }
}

#[test]
fn on_attachment_args_reject_a_document_block_with_an_image_or_audio_mime_and_the_reverse() {
    for mime in ["image/png", "audio/wav", "video/mp4", ""] {
        let v = json!({"attachments":[doc_block(mime)]});
        assert!(
            validate(SchemaKind::HookOnAttachmentArgs, &v).is_err(),
            "document/{mime:?}"
        );
    }
    // An image block may not carry a document mime (the existing image rule still holds).
    let mut img = att_block();
    img["mimeType"] = json!("application/pdf");
    assert!(validate(
        SchemaKind::HookOnAttachmentArgs,
        &json!({"attachments":[img]})
    )
    .is_err());
    // And "document" is the only new type name.
    let mut other = doc_block("application/pdf");
    other["type"] = json!("file");
    assert!(validate(
        SchemaKind::HookOnAttachmentArgs,
        &json!({"attachments":[other]})
    )
    .is_err());
}

fn lifecycle() -> serde_json::Value {
    json!({"principal":"0b9a1f9e-1c5e-4d52-9a3e-7f1d2c3b4a5d","event":"erased",
           "event_id":"6f1d2c3b-4a5d-4e52-8a3e-0b9a1f9e1c5e",
           "occurred_at":"2026-10-19T12:00:00.123456Z"})
}

#[test]
fn lifecycle_args_accept_and_reject() {
    assert!(validate(SchemaKind::HookLifecycleArgs, &lifecycle()).is_ok());
    for (k, v) in [
        ("event", json!("deleted")),
        ("principal", json!("not-a-uuid")),
        ("event_id", json!(7)),
        ("occurred_at", json!("yesterday")),
        ("extra", json!(true)),
    ] {
        let mut b = lifecycle();
        b[k] = v;
        assert!(validate(SchemaKind::HookLifecycleArgs, &b).is_err(), "{k}");
    }
    let mut b = lifecycle();
    b.as_object_mut().unwrap().remove("event_id");
    assert!(validate(SchemaKind::HookLifecycleArgs, &b).is_err());
}

fn task_complete() -> serde_json::Value {
    json!({"event":"task_completed","event_id":"6f1d2c3b-4a5d-4e52-8a3e-0b9a1f9e1c5e",
           "occurred_at":"2026-10-28T12:00:00.123456Z","task_id":"0b9a1f9e-1c5e-4d52-9a3e-7f1d2c3b4a5d",
           "principal":"1b9a1f9e-1c5e-4d52-9a3e-7f1d2c3b4a5d","status":"completed","origin_capability":"echo",
           "origin_tool":"slow_task","channel_instance":"http-1","created_at":"2026-10-28T11:00:00.000000Z",
           "ended_at":"2026-10-28T12:00:00.123456Z","progress_note":null,"description":"scan example.org"})
}

#[test]
fn task_complete_args_accept_and_reject() {
    use kubeclaw_proto::SchemaKind::HookOnTaskCompleteArgs as K;
    assert!(validate(K, &task_complete()).is_ok());
    let mut with_result = task_complete();
    with_result["result"] = json!("found 3 issues");
    with_result["result_truncated"] = json!(false);
    assert!(validate(K, &with_result).is_ok());
    let mut job = task_complete();
    job["origin_tool"] = json!(null);
    job["progress_note"] = json!("halfway");
    assert!(validate(K, &job).is_ok(), "origin_tool and progress_note may be null / a string");
    // forward compatibility: unknown keys are allowed
    let mut extra = task_complete();
    extra["future_field"] = json!(1);
    assert!(validate(K, &extra).is_ok());
    for (k, v) in [
        ("event", json!("task_ended")),
        ("event_id", json!("not-a-uuid")),
        ("task_id", json!(7)),
        ("principal", json!("x")),
        ("status", json!("running")),
        ("occurred_at", json!("yesterday")),
        ("channel_instance", json!(null)),
        ("description", json!(null)),
        ("result", json!(null)),
        ("result", json!(5)),
        ("result_truncated", json!("no")),
    ] {
        let mut b = task_complete();
        b[k] = v;
        assert!(validate(K, &b).is_err(), "{k}");
    }
    for k in ["event", "event_id", "occurred_at", "task_id", "principal", "status", "origin_capability",
              "origin_tool", "channel_instance", "created_at", "ended_at", "progress_note", "description"] {
        let mut b = task_complete();
        b.as_object_mut().unwrap().remove(k);
        assert!(validate(K, &b).is_err(), "{k} is required");
    }
}

#[test]
fn a_cancelled_payload_requires_both_members_and_no_other_status_may_carry_them() {
    use kubeclaw_proto::SchemaKind::HookOnTaskCompleteArgs as K;
    let cancelled = || {
        let mut b = task_complete();
        b["status"] = json!("cancelled");
        b["end_reason"] = json!("capability_removed");
        b["actor"] = json!("system");
        b
    };
    assert!(validate(K, &cancelled()).is_ok());
    for k in ["end_reason", "actor"] {
        let mut b = cancelled();
        b.as_object_mut().unwrap().remove(k);
        assert!(validate(K, &b).is_err(), "cancelled without {k}");
    }
    for status in ["completed", "failed", "timed_out"] {
        for (k, v) in [("end_reason", "cancelled"), ("actor", "user")] {
            let mut b = task_complete();
            b["status"] = json!(status);
            b[k] = json!(v);
            assert!(validate(K, &b).is_err(), "{status} with {k}");
        }
    }
    for r in ["cancelled", "capability_removed", "tasks_undeclared", "conversation_deleted", "refused", "other"] {
        let mut b = cancelled();
        b["end_reason"] = json!(r);
        assert!(validate(K, &b).is_ok(), "{r}");
    }
    for a in ["user", "operator", "capability", "system"] {
        let mut b = cancelled();
        b["actor"] = json!(a);
        assert!(validate(K, &b).is_ok(), "{a}");
    }
    for (k, v) in [("end_reason", "deadline"), ("end_reason", "nope"), ("actor", "nobody")] {
        let mut b = cancelled();
        b[k] = json!(v);
        assert!(validate(K, &b).is_err(), "{k}={v}");
    }
    let mut extra = cancelled();
    extra["future_field"] = json!(1);
    extra["result"] = json!("text");
    assert!(validate(K, &extra).is_ok(), "unknown keys and a result still validate; the worker never sends a result");
}

#[test]
fn the_manifest_schema_accepts_the_task_hook_and_include_result_only_as_a_boolean() {
    let m = |v: serde_json::Value| validate(SchemaKind::ManifestCapability, &cap_with(v)).is_ok();
    assert!(m(json!({"hooks": ["kubeclaw.on_task_complete"]})));
    assert!(m(json!({"hooks": ["kubeclaw/on_task_complete"]})));
    assert!(!m(json!({"hooks": ["kubeclaw.on_task_completed"]})));
    assert!(m(json!({"hooks": ["kubeclaw.on_task_complete"],
        "hook_config": {"kubeclaw.on_task_complete": {"budget_secs": 5, "include_result": true}}})));
    assert!(m(json!({"hook_config": {"kubeclaw/on_task_complete": {"include_result": false}}})));
    for bad in [json!("yes"), json!(1), json!(null), json!([])] {
        assert!(!m(json!({"hook_config": {"kubeclaw.on_task_complete": {"include_result": bad}}})), "{bad}");
    }
}

#[test]
fn hook_result_accepts_empty_content_user_message_and_extra_keys() {
    for v in [
        json!({"content":[]}),
        json!({"content":[{"type":"text","text":"a caption"}],"isError":false}),
        json!({"content":[],"isError":true,"_meta":{"kubeclaw/user_message":"too large","other":1}}),
        json!({"content":[],"structuredContent":{"a":1},"vendor":true}),
    ] {
        assert!(validate(SchemaKind::HookResult, &v).is_ok(), "{v}");
    }
}

#[test]
fn hook_result_rejects_malformed() {
    for v in [
        json!({}),
        json!({"content":"x"}),
        json!({"content":[{"type":"text"}]}),
        json!({"content":[],"isError":"yes"}),
        json!({"content":[],"_meta":{"kubeclaw/user_message":5}}),
        json!({"content":[],"_meta":"x"}),
    ] {
        assert!(validate(SchemaKind::HookResult, &v).is_err(), "{v}");
    }
}

#[test]
fn on_turn_pre_args_accept_with_and_without_text() {
    for kind in ["inbound", "scheduled", "task_result"] {
        let v = json!({"turn_kind": kind, "first_turn": false});
        assert!(
            validate(SchemaKind::HookOnTurnPreArgs, &v).is_ok(),
            "{kind}"
        );
    }
    let v = json!({"turn_kind":"inbound","first_turn":true,"text":""});
    assert!(validate(SchemaKind::HookOnTurnPreArgs, &v).is_ok());
}

#[test]
fn on_turn_pre_args_reject_drift() {
    let bad = |v: serde_json::Value| validate(SchemaKind::HookOnTurnPreArgs, &v).is_err();
    assert!(bad(
        json!({"turn_kind":"inbound","first_turn":true,"extra":1})
    ));
    assert!(bad(json!({"turn_kind":"nope","first_turn":true})));
    assert!(
        bad(json!({"turn_kind":"inbound"})),
        "first_turn is required"
    );
    assert!(bad(json!({"first_turn":true})), "turn_kind is required");
    assert!(bad(json!({"turn_kind":"inbound","first_turn":"yes"})));
    assert!(bad(
        json!({"turn_kind":"inbound","first_turn":true,"text":1})
    ));
}

#[test]
fn on_turn_post_args_accept_minimal_and_full() {
    for outcome in ["completed", "refused", "failed", "cancelled"] {
        let v = json!({"turn_kind": "inbound", "outcome": outcome});
        assert!(
            validate(SchemaKind::HookOnTurnPostArgs, &v).is_ok(),
            "{outcome}"
        );
    }
    let v = json!({"turn_kind":"task_result","outcome":"completed","text":"","reply":""});
    assert!(validate(SchemaKind::HookOnTurnPostArgs, &v).is_ok());
}

#[test]
fn on_turn_post_args_reject_drift() {
    let bad = |v: serde_json::Value| validate(SchemaKind::HookOnTurnPostArgs, &v).is_err();
    assert!(bad(json!({"turn_kind":"inbound"})), "outcome is required");
    assert!(bad(json!({"outcome":"completed"})), "turn_kind is required");
    assert!(bad(json!({"turn_kind":"inbound","outcome":"timed_out"})));
    assert!(bad(json!({"turn_kind":"nope","outcome":"completed"})));
    assert!(bad(
        json!({"turn_kind":"inbound","outcome":"completed","extra":1})
    ));
    assert!(bad(
        json!({"turn_kind":"inbound","outcome":"completed","reply":1})
    ));
    assert!(bad(
        json!({"turn_kind":"inbound","outcome":"completed","text":null})
    ));
}

fn cap_manifest(hooks: serde_json::Value, hook_config: serde_json::Value) -> serde_json::Value {
    json!({"name": "c", "image": format!("r.example/c@sha256:{}", "0".repeat(64)),
           "endpoint": "http://c:8080/mcp", "credentials": [], "hooks": hooks, "hook_config": hook_config})
}

#[test]
fn manifest_accepts_on_tool_result_in_both_spellings_and_the_new_members() {
    for h in ["kubeclaw.on_tool_result", "kubeclaw/on_tool_result"] {
        let m = cap_manifest(
            json!([h]),
            json!({ h: {"on_error": "open", "include_content": true, "budget_secs": 30} }),
        );
        assert!(validate(SchemaKind::ManifestCapability, &m).is_ok(), "{h}");
    }
    let m = cap_manifest(
        json!(["kubeclaw.on_turn_pre"]),
        json!({"kubeclaw.on_turn_pre": {"on_error": "closed"}}),
    );
    assert!(validate(SchemaKind::ManifestCapability, &m).is_ok());
    // A string that is not open/closed passes the SCHEMA (the PUT rule in hook_config_errors gives its exact message).
    let m = cap_manifest(
        json!(["kubeclaw.on_turn_pre"]),
        json!({"kubeclaw.on_turn_pre": {"on_error": "close"}}),
    );
    assert!(validate(SchemaKind::ManifestCapability, &m).is_ok());
}

#[test]
fn manifest_refuses_mistyped_guard_members() {
    for bad in [
        json!({"on_error": 5}),
        json!({"on_error": true}),
        json!({"include_content": "yes"}),
        json!({"on_errors": "open"}),
    ] {
        let m = cap_manifest(
            json!(["kubeclaw.on_tool_result"]),
            json!({"kubeclaw.on_tool_result": bad.clone()}),
        );
        assert!(
            validate(SchemaKind::ManifestCapability, &m).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn manifest_accepts_include_rich_and_refuses_a_non_boolean() {
    for h in ["kubeclaw.on_turn_reply", "kubeclaw/on_turn_reply"] {
        for v in [true, false] {
            let m = cap_manifest(json!([h]), json!({ h: {"include_rich": v, "on_error": "closed"} }));
            assert!(validate(SchemaKind::ManifestCapability, &m).is_ok(), "{h} {v}");
        }
    }
    for bad in [json!("yes"), json!(1), json!(null), json!([true])] {
        let m = cap_manifest(json!(["kubeclaw.on_turn_reply"]), json!({"kubeclaw.on_turn_reply": {"include_rich": bad.clone()}}));
        assert!(validate(SchemaKind::ManifestCapability, &m).is_err(), "{bad}");
    }
}

#[test]
fn on_tool_result_args_accept_all_five_sources_with_and_without_content() {
    for source in ["builtin", "registry", "capability", "sandbox", "task"] {
        let mut v = json!({"tool": "echo__echo", "source": source, "is_error": false, "filtered": false, "turn_kind": "inbound"});
        if source == "capability" {
            v["capability"] = json!("echo");
            v["raw_tool"] = json!("echo");
        }
        assert!(
            validate(SchemaKind::HookOnToolResultArgs, &v).is_ok(),
            "{source}"
        );
        let mut v = json!({"tool": "t", "source": source, "is_error": true, "filtered": false, "turn_kind": "task_result",
                       "content": [{"type": "text", "text": "x"}, {"type": "image", "data": "AA==", "mimeType": "image/png"}]});
        if source == "capability" {
            v["capability"] = json!("c");
            v["raw_tool"] = json!("t");
        }
        assert!(
            validate(SchemaKind::HookOnToolResultArgs, &v).is_ok(),
            "{source}"
        );
    }
    for kind in ["inbound", "scheduled", "task_result", "agent_run"] {
        let v = json!({"tool": "t", "source": "builtin", "is_error": false, "filtered": false, "turn_kind": kind});
        assert!(
            validate(SchemaKind::HookOnToolResultArgs, &v).is_ok(),
            "{kind}"
        );
    }
}

/// Subagents (docs/specs/2026-11-21-v2-subagents.md Q14): the inner calls of a run report `turn_kind: "agent_run"` to the tool-call and
/// tool-result guards, and ONLY to them: a run never reaches a turn-level hook, so those enums stay closed over it.
#[test]
fn agent_run_is_a_turn_kind_of_the_tool_hooks_only() {
    let call = json!({"tool": "t", "source": "capability", "turn_kind": "agent_run", "arguments": {}, "capability": "c", "raw_tool": "r"});
    assert!(validate(SchemaKind::HookOnToolCallArgs, &call).is_ok());
    let mut twin = call.clone();
    twin["turn_kind"] = json!("inbound");
    assert!(validate(SchemaKind::HookOnToolCallArgs, &twin).is_ok(), "the twin differs only in the kind");
    let result = json!({"tool": "t", "source": "builtin", "is_error": false, "filtered": false, "turn_kind": "agent_run"});
    assert!(validate(SchemaKind::HookOnToolResultArgs, &result).is_ok());
    let turn_level = json!({"turn_kind": "agent_run", "first_turn": true});
    assert!(validate(SchemaKind::HookOnTurnPreArgs, &turn_level).is_err());
    assert!(validate(SchemaKind::HookOnTurnReplyArgs, &json!({"turn_kind": "agent_run", "reply": "r"})).is_err());
    assert!(validate(SchemaKind::HookOnTurnPostArgs, &json!({"turn_kind": "agent_run", "outcome": "completed", "text": "", "reply": ""})).is_err());
    assert!(validate(SchemaKind::HookOnTurnPreArgs, &json!({"turn_kind": "inbound", "first_turn": true})).is_ok(), "twin");
}

#[test]
fn on_tool_result_args_reject_drift() {
    let base = json!({"tool": "t", "source": "builtin", "is_error": false, "filtered": false, "turn_kind": "inbound"});
    let with = |k: &str, v: serde_json::Value| {
        let mut b = base.clone();
        b[k] = v;
        b
    };
    let bad = |v: serde_json::Value| validate(SchemaKind::HookOnToolResultArgs, &v).is_err();
    assert!(
        bad(with("extra", json!(1))),
        "additionalProperties is false (tool arguments and tool_use_id are never args)"
    );
    assert!(bad(with("arguments", json!({}))));
    assert!(bad(with("tool_use_id", json!("x"))));
    assert!(bad(with("source", json!("gateway"))));
    assert!(bad(with("turn_kind", json!("nope"))));
    assert!(bad(with("is_error", json!("no"))));
    assert!(bad(with("filtered", json!("true"))));
    assert!(bad(with("filtered", json!(1))));
    assert!(!bad(with("filtered", json!(true))));
    assert!(bad(with("tool", json!(1))));
    assert!(bad(with("content", json!("text"))));
    for required in ["tool", "source", "is_error", "turn_kind", "filtered"] {
        let mut b = base.clone();
        b.as_object_mut().unwrap().remove(required);
        assert!(bad(b), "{required} is required");
    }
}

#[test]
fn hook_result_documents_the_verdict_key() {
    let ok = json!({"content": [], "isError": true, "_meta": {"kubeclaw/verdict": "deny", "kubeclaw/user_message": "no"}});
    assert!(validate(SchemaKind::HookResult, &ok).is_ok());
    let ok = json!({"content": [{"type": "text", "text": "[x]"}], "_meta": {"kubeclaw/verdict": "replace"}});
    assert!(validate(SchemaKind::HookResult, &ok).is_ok());
    // An unknown string is a runtime Failure, not a schema error; a non-string is both.
    assert!(validate(
        SchemaKind::HookResult,
        &json!({"content": [], "_meta": {"kubeclaw/verdict": "maybe"}})
    )
    .is_ok());
    assert!(validate(
        SchemaKind::HookResult,
        &json!({"content": [], "_meta": {"kubeclaw/verdict": 5}})
    )
    .is_err());
}

#[test]
fn hook_result_documents_the_notice_key_and_stays_open() {
    let ok = json!({"content": [], "_meta": {"kubeclaw/notice": "echo noticed a tool result"}});
    assert!(validate(SchemaKind::HookResult, &ok).is_ok());
    let all = json!({"content": [], "isError": true, "_meta": {
        "kubeclaw/verdict": "deny", "kubeclaw/user_message": "no", "kubeclaw/notice": "n", "kubeclaw/consumed": true,
        "kubeclaw/arguments": {}, "vendor": 1}});
    assert!(validate(SchemaKind::HookResult, &all).is_ok(), "the pinned _meta keys together, plus an unknown one");
    for bad in [json!(5), json!(null), json!({}), json!(true), json!([])] {
        assert!(
            validate(SchemaKind::HookResult, &json!({"content": [], "_meta": {"kubeclaw/notice": bad}})).is_err(),
            "{bad}"
        );
    }
    let raw = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/schemas/hook-result.schema.json")).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let d = doc["description"].as_str().unwrap();
    for needle in ["kubeclaw/notice", "on_tool_result", "on_turn_post", "on_task_complete"] {
        assert!(d.contains(needle), "the description names {needle}");
    }
    assert!(doc.get("additionalProperties").is_none(), "the schema stays open");
}

#[test]
fn hook_result_documents_the_drop_rich_key() {
    let raw = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/schemas/hook-result.schema.json")).unwrap();
    assert!(raw.contains("kubeclaw/drop_rich"));
    for v in [true, false] {
        let ok = json!({"content": [], "_meta": {"kubeclaw/drop_rich": v}});
        assert!(validate(SchemaKind::HookResult, &ok).is_ok(), "{v}");
    }
    let bad = json!({"content": [], "_meta": {"kubeclaw/drop_rich": "true"}});
    assert!(validate(SchemaKind::HookResult, &bad).is_err());
}

#[test]
fn hook_result_resource_link_requires_a_uri() {
    let hr = |item: serde_json::Value| validate(SchemaKind::HookResult, &json!({"content": [item]}));
    assert!(hr(json!({"type": "resource_link"})).is_err(), "a resource_link needs a uri");
    assert!(hr(json!({"type": "resource_link", "uri": "kubeclaw://x", "title": "X"})).is_ok());
    assert!(hr(json!({"type": "resource_link", "uri": 5})).is_err(), "uri is a string");
    assert!(hr(json!({"type": "resource_link", "uri": "u", "title": 5})).is_err(), "title is a string");
    assert!(hr(json!({"type": "text", "text": "t", "uri": "u"})).is_ok(), "a text item may carry extra members");
    let open = json!({"content": [], "vendor": 1});
    assert!(validate(SchemaKind::HookResult, &open).is_ok(), "the schema stays open");
}

#[test]
fn on_turn_reply_args_accept_the_documented_shapes_and_refuse_drift() {
    let ok = |v: serde_json::Value| validate(SchemaKind::HookOnTurnReplyArgs, &v).is_ok();
    for kind in ["inbound", "scheduled", "task_result"] {
        assert!(ok(json!({"turn_kind": kind, "reply": "hello"})), "{kind}");
    }
    assert!(
        ok(json!({"turn_kind": "inbound", "reply": ""})),
        "an empty (rich-only) reply is valid"
    );
    assert!(ok(
        json!({"turn_kind": "inbound", "reply": "r", "text": "t"})
    ));
    assert!(
        ok(json!({"turn_kind": "task_result", "reply": "r"})),
        "text is absent for a task-result turn"
    );
    assert!(!ok(json!({"turn_kind": "inbound"})), "reply is required");
    assert!(!ok(json!({"reply": "r"})), "turn_kind is required");
    assert!(!ok(json!({"turn_kind": "nope", "reply": "r"})));
    assert!(!ok(
        json!({"turn_kind": "inbound", "reply": "r", "extra": 1})
    ));
    assert!(!ok(json!({"turn_kind": "inbound", "reply": 1})));
    assert!(!ok(
        json!({"turn_kind": "inbound", "reply": "r", "text": null})
    ));
}

#[test]
fn on_turn_reply_args_rich_is_optional_closed_and_exact() {
    let ok = |v: serde_json::Value| validate(SchemaKind::HookOnTurnReplyArgs, &v).is_ok();
    let with = |rich: serde_json::Value| json!({"turn_kind": "inbound", "reply": "r", "rich": rich});
    let sha = "a".repeat(64);
    let item = |extra: serde_json::Value| {
        let mut i = json!({"source": "tool", "mimeType": "image/png", "size": 70, "sha256": sha.clone()});
        for (k, v) in extra.as_object().unwrap() {
            i[k] = v.clone();
        }
        i
    };
    // absent is today's shape; present needs both arrays
    assert!(ok(json!({"turn_kind": "inbound", "reply": "r"})));
    assert!(ok(with(json!({"attachments": [], "links": []}))));
    assert!(ok(json!({"turn_kind": "inbound", "reply": "", "text": "t", "rich": {"attachments": [], "links": [{"uri": "https://example.com/a"}]}})));
    assert!(!ok(with(json!({"attachments": []}))), "links is required inside rich");
    assert!(!ok(with(json!({"links": []}))), "attachments is required inside rich");
    assert!(!ok(with(json!({}))));
    assert!(!ok(with(json!(null))));
    assert!(!ok(with(json!([]))));
    assert!(!ok(with(json!({"attachments": [], "links": [], "extra": 1}))), "rich is closed");
    // attachments
    assert!(ok(with(json!({"attachments": [item(json!({"data": "aGk="}))], "links": []}))));
    assert!(ok(with(json!({"attachments": [item(json!({"data_omitted": true}))], "links": []}))));
    assert!(ok(with(json!({"attachments": [item(json!({"source": "task", "name": "output.txt", "mimeType": "text/plain", "size": 0}))], "links": []}))));
    assert!(ok(with(json!({"attachments": [item(json!({})), item(json!({}))], "links": []}))), "no bound on duplicates here: the turn dedupes");
    for (bad, why) in [
        (item(json!({"data": "aGk=", "data_omitted": true})), "data and data_omitted together"),
        (item(json!({"data_omitted": false})), "data_omitted is only ever true"),
        (item(json!({"data": 5})), "data is a string"),
        (item(json!({"source": "other"})), "source enum"),
        (item(json!({"size": -1})), "negative size"),
        (item(json!({"size": 1.5})), "fractional size"),
        (item(json!({"sha256": "A".repeat(64)})), "upper-case sha"),
        (item(json!({"sha256": "a".repeat(63)})), "short sha"),
        (item(json!({"name": ""})), "empty name"),
        (item(json!({"name": "n".repeat(201)})), "long name"),
        (item(json!({"mimeType": ""})), "empty mime"),
        (item(json!({"index": 0})), "no index"),
        (item(json!({"extra": 1})), "closed item"),
    ] {
        assert!(!ok(with(json!({"attachments": [bad.clone()], "links": []}))), "{why}: {bad}");
    }
    for field in ["source", "mimeType", "size", "sha256"] {
        let mut i = item(json!({}));
        i.as_object_mut().unwrap().remove(field);
        assert!(!ok(with(json!({"attachments": [i], "links": []}))), "{field} is required");
    }
    let eleven: Vec<serde_json::Value> = (0..11).map(|_| item(json!({}))).collect();
    assert!(!ok(with(json!({"attachments": eleven, "links": []}))), "at most 10 attachments");
    let ten: Vec<serde_json::Value> = (0..10).map(|_| item(json!({}))).collect();
    assert!(ok(with(json!({"attachments": ten, "links": []}))));
    // links
    assert!(ok(with(json!({"attachments": [], "links": [{"uri": "https://example.com/a", "title": "A"}]}))));
    for (bad, why) in [
        (json!({"title": "A"}), "uri is required"),
        (json!({"uri": ""}), "empty uri"),
        (json!({"uri": "u".repeat(2049)}), "long uri"),
        (json!({"uri": "https://e.com", "title": ""}), "empty title"),
        (json!({"uri": "https://e.com", "title": "t".repeat(201)}), "long title"),
        (json!({"uri": "https://e.com", "extra": 1}), "closed link"),
    ] {
        assert!(!ok(with(json!({"attachments": [], "links": [bad.clone()]}))), "{why}: {bad}");
    }
    let twenty_one: Vec<serde_json::Value> = (0..21).map(|i| json!({"uri": format!("https://e.com/{i}")})).collect();
    assert!(!ok(with(json!({"attachments": [], "links": twenty_one}))), "at most 20 links");
}

#[test]
fn on_turn_post_args_accept_metadata_and_refuse_a_bad_shape() {
    let base = json!({"turn_kind": "inbound", "outcome": "completed"});
    let with = |extra: serde_json::Value| {
        let mut v = base.clone();
        for (k, val) in extra.as_object().unwrap() {
            v[k] = val.clone();
        }
        v
    };
    let tool =
        json!({"name": "echo__echo", "source": "capability", "outcome": "ok", "duration_ms": 12});
    let usage = json!({"input_tokens": 1830, "output_tokens": 214, "model_calls": 2});
    let ok = |v: serde_json::Value| validate(SchemaKind::HookOnTurnPostArgs, &v).is_ok();
    assert!(ok(with(json!({"tools": [tool], "usage": usage}))));
    assert!(
        ok(with(json!({"tools": [], "usage": {"model_calls": 0}}))),
        "input/output tokens are optional"
    );
    assert!(ok(with(
        json!({"tools": [tool], "tools_truncated": true, "usage": usage})
    )));
    assert!(ok(with(
        json!({"tools": [], "usage": {"input_tokens": u64::MAX, "output_tokens": u64::MAX, "model_calls": 0}})
    )));
    for source in ["registry", "builtin", "unknown"] {
        let mut t = tool.clone();
        t["source"] = json!(source);
        assert!(ok(with(json!({"tools": [t], "usage": usage}))), "{source}");
    }
    for outcome in ["error", "refused", "denied", "withheld"] {
        let mut t = tool.clone();
        t["outcome"] = json!(outcome);
        assert!(ok(with(json!({"tools": [t], "usage": usage}))), "{outcome}");
    }
    let bad = |extra: serde_json::Value| !ok(with(extra));
    let with_tool = |f: &dyn Fn(&mut serde_json::Value)| {
        let mut t = tool.clone();
        f(&mut t);
        json!({"tools": [t], "usage": usage})
    };
    assert!(
        bad(with_tool(&|t| t["source"] = json!("nope"))),
        "bad source"
    );
    assert!(
        bad(with_tool(&|t| t["outcome"] = json!("nope"))),
        "bad outcome"
    );
    assert!(
        bad(with_tool(&|t| t["duration_ms"] = json!(-1))),
        "negative duration"
    );
    assert!(
        bad(with_tool(&|t| t["extra"] = json!(1))),
        "unknown tool key"
    );
    assert!(
        bad(with_tool(&|t| {
            t.as_object_mut().unwrap().remove("duration_ms");
        })),
        "missing duration"
    );
    assert!(
        bad(json!({"tools": [], "usage": {"input_tokens": -1, "model_calls": 0}})),
        "negative tokens"
    );
    assert!(
        bad(json!({"tools": [], "usage": {"input_tokens": 1}})),
        "model_calls is required"
    );
    assert!(
        bad(json!({"tools": [], "usage": {"model_calls": 0, "extra": 1}})),
        "unknown usage key"
    );
    assert!(
        bad(json!({"tools": [], "tools_truncated": false, "usage": {"model_calls": 0}})),
        "tools_truncated only when true"
    );
    let sixty_five: Vec<_> = (0..65).map(|_| tool.clone()).collect();
    assert!(
        bad(json!({"tools": sixty_five, "usage": usage})),
        "at most 64 tools"
    );
    let sixty_four: Vec<_> = (0..64).map(|_| tool.clone()).collect();
    assert!(ok(with(
        json!({"tools": sixty_four, "tools_truncated": true, "usage": usage})
    )));
}

#[test]
fn the_manifest_accepts_the_reply_hook_in_both_spellings_and_include_metadata() {
    for h in ["kubeclaw.on_turn_reply", "kubeclaw/on_turn_reply"] {
        let m = cap_manifest(
            json!([h]),
            json!({ h: {"on_error": "open", "include_text": true, "budget_secs": 30} }),
        );
        assert!(validate(SchemaKind::ManifestCapability, &m).is_ok(), "{h}");
    }
    let m = cap_manifest(
        json!(["kubeclaw.on_turn_post"]),
        json!({"kubeclaw.on_turn_post": {"include_metadata": true}}),
    );
    assert!(validate(SchemaKind::ManifestCapability, &m).is_ok());
    let m = cap_manifest(
        json!(["kubeclaw.on_turn_post"]),
        json!({"kubeclaw.on_turn_post": {"include_metadata": "yes"}}),
    );
    assert!(
        validate(SchemaKind::ManifestCapability, &m).is_err(),
        "a non-boolean include_metadata is a shape error"
    );
    let m = cap_manifest(
        json!(["kubeclaw.on_turn_reply"]),
        json!({"kubeclaw.on_turn_replyy": {}}),
    );
    assert!(
        validate(SchemaKind::ManifestCapability, &m).is_err(),
        "a misspelt hook_config key"
    );
}

// --- egress profiles: egress-profiles.schema.json ------------------------------------------------------------------

fn profile_file(profile: serde_json::Value) -> serde_json::Value {
    json!({"profiles": [profile]})
}

fn minimal_profile() -> serde_json::Value {
    json!({"name": "scan", "tools": [{"name": "nmap_scan", "image": "ghcr.io/x/nmap@sha256:abc"}]})
}

#[test]
fn accepts_egress_profiles_in_each_documented_shape() {
    for file in [
        json!({"profiles": []}),
        profile_file(minimal_profile()),
        profile_file(json!({
            "name": "scan-raw", "tools": [{"name": "nmap_scan", "image": "ghcr.io/x/nmap:7.95"}],
            "dns": "cluster", "capabilities": ["NET_RAW"], "ping": true, "requires_approval": true
        })),
        profile_file(json!({
            "name": "a", "tools": [{"name": "t1", "image": "i1"}, {"name": "t2", "image": "i2"}],
            "dns": "restricted", "capabilities": []
        })),
        profile_file(json!({"name": "roll", "tools": [{"name": "t1", "images": ["i1@sha256:aa", "i1@sha256:bb"]}]})),
        profile_file(json!({"name": "one", "tools": [{"name": "t1", "images": ["i1"]}, {"name": "t2", "image": "i2"}]})),
        profile_file(json!({"name": "max", "tools": [{"name": "t1", "images": (0..8).map(|n| format!("i{n}")).collect::<Vec<_>>()}]})),
    ] {
        assert!(validate(SchemaKind::EgressProfiles, &file).is_ok(), "{file}");
    }
}

#[test]
fn rejects_egress_profiles_with_a_bad_member_or_a_foreign_field() {
    let with = |k: &str, v: serde_json::Value| {
        let mut p = minimal_profile();
        p[k] = v;
        profile_file(p)
    };
    let mut cases = vec![
        json!({}),                                                       // profiles is required
        json!({"profiles": [], "extra": 1}),                              // no foreign root key
        json!({"profiles": {}}),
        with("name", json!("Scan")),                                      // upper case
        with("name", json!("")),
        with("name", json!("-a")),
        with("name", json!("a-")),
        with("name", json!("a".repeat(64))),                              // 63 is the DNS-label limit
        with("name", json!("a_b")),
        with("tools", json!([])),                                         // non-empty
        with("tools", json!([{"name": "t"}])),                            // image required
        with("tools", json!([{"image": "i"}])),                           // name required
        with("tools", json!([{"name": "T", "image": "i"}])),              // tool names are [a-z0-9_]+
        with("tools", json!([{"name": "t", "image": "has space"}])),
        with("tools", json!([{"name": "t", "image": ""}])),
        with("tools", json!([{"name": "t", "image": "i", "extra": 1}])),
        with("dns", json!("both")),
        with("dns", json!("Cluster")),
        with("capabilities", json!(["NET_ADMIN"])),                       // NET_RAW is the only capability
        with("capabilities", json!(["net_raw"])),
        with("capabilities", json!(["NET_RAW", "NET_RAW"])),              // unique
        with("capabilities", json!("NET_RAW")),
        with("ping", json!("yes")),
        with("requires_approval", json!(1)),
        with("hostNetwork", json!(true)),                                 // additionalProperties: false

        with("tools", json!([{"name": "t", "images": []}])),              // images: at least one
        with("tools", json!([{"name": "t", "images": ["i", "i"]}])),      // images: unique
        with("tools", json!([{"name": "t", "image": "i", "images": ["j"]}])), // exactly one of image and images
        with("tools", json!([{"name": "t", "images": (0..9).map(|n| format!("i{n}")).collect::<Vec<_>>()}])), // at most 8
        with("tools", json!([{"name": "t", "images": [3]}])),             // strings only
        with("tools", json!([{"name": "t", "images": ["has space"]}])),
        with("tools", json!([{"name": "t", "images": "i"}])),             // a list, not a string
    ];
    let mut no_name = minimal_profile();
    no_name.as_object_mut().unwrap().remove("name");
    cases.push(profile_file(no_name));
    for file in cases {
        assert!(validate(SchemaKind::EgressProfiles, &file).is_err(), "{file}");
    }
    // Control: the untouched base is valid, and so are the 63-character boundary and a digit-leading name.
    assert!(validate(SchemaKind::EgressProfiles, &profile_file(minimal_profile())).is_ok());
    assert!(validate(SchemaKind::EgressProfiles, &with("name", json!("a".repeat(63)))).is_ok());
    assert!(validate(SchemaKind::EgressProfiles, &with("name", json!("9-lives"))).is_ok());
}

#[test]
fn uses_attachments_is_a_boolean_on_tools_and_capabilities() {
    for (kind, base) in [
        (SchemaKind::ManifestTool, tool_with(json!({}))),
        (SchemaKind::ManifestCapability, capability_with(json!({}))),
    ] {
        let with = |uses: serde_json::Value| {
            let mut m = base.clone();
            m["uses"] = uses;
            m
        };
        for ok in [json!({"attachments": true}), json!({"attachments": false}), json!({"attachments": true, "embeddings": true})] {
            assert!(validate(kind, &with(ok.clone())).is_ok(), "{kind:?} {ok}");
        }
        for bad in [json!({"attachments": "yes"}), json!({"attachments": 1}), json!({"attachments": null})] {
            assert!(validate(kind, &with(bad.clone())).is_err(), "{kind:?} {bad}");
        }
    }
}

#[test]
fn hook_config_scope_is_a_closed_enum_of_three_strings() {
    let ok = |v: serde_json::Value| validate(SchemaKind::ManifestCapability, &cap_with(v)).is_ok();
    assert!(ok(json!({"hook_config": {"kubeclaw.on_turn_pre": {"scope": "all"}}})));
    assert!(ok(json!({"hook_config": {"kubeclaw/on_tool_call": {"scope": "granted", "on_error": "closed"}}})));
    assert!(ok(json!({"hook_config": {"kubeclaw.on_tool_call": {"scope": "own_runs"}}})));
    assert!(!ok(json!({"hook_config": {"kubeclaw.on_tool_call": {"scope": "owns"}}})));
    // the empty string is what a read shows for a stored scope that cannot be read; the PUT check refuses it
    assert!(ok(json!({"hook_config": {"kubeclaw.on_turn_pre": {"scope": ""}}})));
    for bad in [json!("All"), json!("everyone"), json!(true), json!(1), json!(null), json!(["all"])] {
        assert!(!ok(json!({"hook_config": {"kubeclaw.on_turn_pre": {"scope": bad.clone()}}})), "{bad}");
    }
}

#[test]
fn on_tool_call_args_accept_turn_kind_gateway() {
    let ok = |v: serde_json::Value| validate(SchemaKind::HookOnToolCallArgs, &v).is_ok();
    let mut v = json!({"tool": "echo__echo", "source": "capability", "turn_kind": "gateway", "arguments": {"text": "x"},
                       "capability": "echo", "raw_tool": "echo"});
    assert!(ok(v.clone()));
    v["turn_kind"] = json!("nope");
    assert!(!ok(v), "control: a value outside the enum is still refused");
    // the other hooks never run on /mcp, so their schemas do not gain the value
    let pre = json!({"turn_kind": "gateway", "first_turn": true});
    assert!(validate(SchemaKind::HookOnTurnPreArgs, &pre).is_err());
}

#[test]
fn on_tool_call_args_carry_the_target_scope_both_or_neither() {
    let ok = |v: serde_json::Value| validate(SchemaKind::HookOnToolCallArgs, &v).is_ok();
    let base = json!({"tool": "t", "source": "registry", "turn_kind": "agent_run", "arguments": {"a": 1}});
    let with = |members: &[(&str, serde_json::Value)]| {
        let mut v = base.clone();
        for (k, val) in members {
            v[*k] = val.clone();
        }
        v
    };
    let id = json!("6f1b3a52-0c0e-4a52-9b53-0d1d6a3f4e11");
    let scope = json!({"targets": [{"host": "a.example.com", "ports": [80, 443]}]});
    assert!(ok(base.clone()), "neither is valid");
    assert!(ok(with(&[("task_id", id.clone()), ("target_scope", scope.clone())])), "both are valid");
    assert!(!ok(with(&[("task_id", id.clone())])), "task_id alone");
    assert!(!ok(with(&[("target_scope", scope.clone())])), "target_scope alone");
    assert!(!ok(with(&[("task_id", json!(7)), ("target_scope", scope.clone())])), "task_id is a string");
    assert!(!ok(with(&[("task_id", id), ("target_scope", json!("x"))])), "target_scope is an object");
}

#[test]
fn on_tool_call_args_accept_the_documented_shapes_and_refuse_drift() {
    let ok = |v: serde_json::Value| validate(SchemaKind::HookOnToolCallArgs, &v).is_ok();
    let base = |source: &str| json!({"tool": "t", "source": source, "turn_kind": "inbound", "arguments": {"a": 1}});
    let with = |mut v: serde_json::Value, k: &str, val: serde_json::Value| {
        v[k] = val;
        v
    };
    assert!(ok(base("builtin")));
    assert!(ok(base("registry")));
    assert!(ok(base("sandbox")), "a kubeclaw/sandbox_exec call");
    let cap = with(with(base("capability"), "capability", json!("c")), "raw_tool", json!("r"));
    assert!(ok(cap.clone()));
    for kind in ["inbound", "scheduled", "task_result", "agent_run"] {
        assert!(ok(with(base("builtin"), "turn_kind", json!(kind))), "{kind}");
    }
    // each required key
    for k in ["tool", "source", "turn_kind", "arguments"] {
        let mut v = base("builtin");
        v.as_object_mut().unwrap().remove(k);
        assert!(!ok(v), "{k} is required");
    }
    assert!(!ok(with(base("builtin"), "source", json!("task"))), "bad source");
    assert!(!ok(with(base("builtin"), "turn_kind", json!("nope"))), "bad turn_kind");
    // capability / raw_tool come together, and only for source capability
    let mut no_raw = cap.clone();
    no_raw.as_object_mut().unwrap().remove("raw_tool");
    assert!(!ok(no_raw), "capability without raw_tool");
    let mut no_cap = cap;
    no_cap.as_object_mut().unwrap().remove("capability");
    assert!(!ok(no_cap), "raw_tool without capability");
    assert!(!ok(base("capability")), "capability source without either");
    for source in ["builtin", "registry"] {
        assert!(!ok(with(base(source), "capability", json!("c"))), "{source} + capability");
        assert!(!ok(with(base(source), "raw_tool", json!("r"))), "{source} + raw_tool");
    }
    assert!(!ok(with(base("builtin"), "extra", json!(1))), "extra key");
    // `arguments` is unconstrained (clarification 2)
    for a in [json!("s"), json!([1]), json!(null)] {
        assert!(ok(with(base("builtin"), "arguments", a.clone())), "{a}");
    }
}

#[test]
fn capability_manifest_hook_config_retain_accepts_bool_refuses_string_and_null() {
    let ok = |v: serde_json::Value| {
        validate(SchemaKind::ManifestCapability, &cap_with(json!({"hook_config": {"kubeclaw.on_attachment": v}}))).is_ok()
    };
    assert!(ok(json!({"retain": true})) && ok(json!({"retain": false})));
    for bad in [json!("yes"), json!(1), json!(null), json!([true])] {
        assert!(!ok(json!({"retain": bad.clone()})), "{bad}");
    }
}

#[test]
fn hook_result_schema_describes_kubeclaw_retain() {
    let ok = |v: serde_json::Value| {
        validate(SchemaKind::HookResult, &json!({"content": [], "_meta": {"kubeclaw/retain": v}})).is_ok()
    };
    assert!(ok(json!([{"index": 0, "text": "extracted"}, {"index": 3, "text": ""}])));
    assert!(ok(json!([])), "an empty array is valid");
    for bad in [
        json!("text"),
        json!({"index": 0, "text": "t"}),
        json!([{"index": 0}]),
        json!([{"text": "t"}]),
        json!([{"index": -1, "text": "t"}]),
        json!([{"index": "0", "text": "t"}]),
        json!([{"index": 0, "text": 5}]),
        json!([5]),
    ] {
        assert!(!ok(bad.clone()), "{bad}");
    }
    let raw = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/schemas/hook-result.schema.json")).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(doc["properties"]["_meta"]["properties"]["kubeclaw/retain"]["type"], "array");
    assert!(doc["description"].as_str().unwrap().contains("kubeclaw/retain"), "the description names the key");
    assert!(doc.get("additionalProperties").is_none(), "the schema stays open");
}

#[test]
fn warm_scope_accepts_conversation_and_task_only() {
    let sandbox = |warm: serde_json::Value| {
        json!({"name":"s","image":"ghcr.io/x@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
               "description":"d","commands":{"mode":"any"},"warm":warm})
    };
    for scope in ["conversation", "task"] {
        let r = validate(SchemaKind::ManifestSandbox, &sandbox(json!({"scope": scope, "idle_seconds": 60, "max_seconds": 300})));
        assert!(r.is_ok(), "{scope}: {:?}", r.err().map(|e| e.message));
    }
    assert!(validate(SchemaKind::ManifestSandbox, &sandbox(json!({"idle_seconds": 60}))).is_ok(), "scope is optional");
    for bad in [json!("pod"), json!(""), json!(1), json!(null)] {
        assert!(validate(SchemaKind::ManifestSandbox, &sandbox(json!({"scope": bad}))).is_err(), "{bad}");
    }
}

// ---------- capability `tool_timeouts` ----------

#[test]
fn manifest_schema_accepts_tool_timeouts_within_bounds() {
    for ok in [json!({"slow": 1}), json!({"slow": 3600}), json!({"a": 5, "b_c-d": 600}), json!({})] {
        let mut m = capability_with(json!({}));
        m["tool_timeouts"] = ok.clone();
        assert!(validate(SchemaKind::ManifestCapability, &m).is_ok(), "tool_timeouts {ok}");
    }
}

#[test]
fn manifest_schema_rejects_bad_tool_timeouts() {
    let too_many: serde_json::Map<String, serde_json::Value> = (0..257).map(|i| (format!("t{i}"), json!(5))).collect();
    let exactly_max: serde_json::Map<String, serde_json::Value> = (0..256).map(|i| (format!("t{i}"), json!(5))).collect();
    let mut ok = capability_with(json!({}));
    ok["tool_timeouts"] = json!(exactly_max);
    assert!(validate(SchemaKind::ManifestCapability, &ok).is_ok(), "256 entries is the bound");
    for (why, bad) in [
        ("zero", json!({"slow": 0})),
        ("above 3600", json!({"slow": 3601})),
        ("a float", json!({"slow": 1.5})),
        ("a key with a space", json!({"a b": 5})),
        ("a key of 65 characters", json!({"a".repeat(65): 5})),
        ("257 entries", json!(too_many)),
        ("a string value", json!({"slow": "5"})),
        ("not an object", json!([5])),
    ] {
        let mut m = capability_with(json!({}));
        m["tool_timeouts"] = bad;
        assert!(validate(SchemaKind::ManifestCapability, &m).is_err(), "must refuse: {why}");
    }
}

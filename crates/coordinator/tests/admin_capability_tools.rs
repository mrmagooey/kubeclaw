//! Admin PUT/GET of a capability's `tools` against a real admin server and Postgres (docs/specs/2026-11-09-v2-capability-tools.md
//! section 4): echo, normalisation, the exact refusals, the warnings from the pre-put surface, and the health reset.

mod common;

use chrono::Utc;
use common::admin_http::{admin, get_json, manifest, put};
use kubeclaw_store::capability_health::{self, HealthRow};
use serde_json::{json, Value};

fn health_row(name: &str) -> HealthRow {
    HealthRow {
        name: name.into(), status: "healthy".into(), consecutive_failures: 0, last_ok_at: Some(Utc::now()),
        last_checked_at: Some(Utc::now()), last_error: None, seq: 1, writer: None, updated_at: Utc::now(),
    }
}

/// The tools-related warnings only: the fixture's plain-http, non-cluster endpoint adds unrelated ones.
fn warnings(body: &Value) -> Vec<String> {
    body["warnings"]
        .as_array()
        .map(|a| a.iter().map(|w| w.as_str().unwrap().to_string()).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .filter(|w| w.starts_with("tools.") || w.starts_with("approval_tools item") || w.starts_with("parallel_tools item"))
        .collect()
}

#[tokio::test]
async fn tools_round_trip_on_put_get_and_list() {
    let a = admin().await;
    let t = json!({"allow": ["echo"], "pins": {"echo": "a".repeat(64)}, "descriptions": {"echo": "Operator text."}});
    let (s, body) = put(&a, "toolcap", &manifest("toolcap", Some(t.clone()))).await;
    assert_eq!((s, &body["tools"]), (201, &t), "{body}");
    let (_, got) = get_json(&a, "/admin/registry/capabilities/toolcap").await;
    assert_eq!(got["tools"], t);
    let (_, list) = get_json(&a, "/admin/registry/capabilities").await;
    assert!(list.to_string().contains("\"tools\":{"), "{list}");
    let (s, body) = put(&a, "plain", &manifest("plain", None)).await;
    assert_eq!(s, 201, "{body}");
    assert!(body.get("tools").is_none(), "an absent policy has no member: {body}");
}

#[tokio::test]
async fn an_empty_policy_equals_absent_and_allow_nothing_is_kept() {
    let a = admin().await;
    for empty in [json!({}), json!({"pins": {}}), json!({"descriptions": {}}), json!({"pins": {}, "descriptions": {}})] {
        let (s, body) = put(&a, "toolcap", &manifest("toolcap", Some(empty.clone()))).await;
        assert!(s == 200 || s == 201, "{empty}: {s} {body}");
        assert!(body.get("tools").is_none(), "{empty} is stored as absent: {body}");
    }
    let (s, body) = put(&a, "toolcap", &manifest("toolcap", Some(json!({"allow": []})))).await;
    assert_eq!((s, &body["tools"]), (200, &json!({"allow": []})), "{body}");
}

#[tokio::test]
async fn each_invalid_policy_is_a_400_invalid_manifest_with_the_exact_message_and_field() {
    let a = admin().await;
    let p = "a".repeat(64);
    let cases: Vec<(Value, &str)> = vec![
        (json!({"allow": ["a"], "pins": {"zz": p.clone(), "b": p.clone()}}), "tools.pins names b, which tools.allow does not list"),
        (json!({"allow": ["a"], "descriptions": {"y": "x", "c": "x"}}), "tools.descriptions names c, which tools.allow does not list"),
        (json!({"allow": [], "pins": {"a": p.clone()}}), "tools.pins names a, which tools.allow does not list"),
        (json!({"allow": ["a"], "pins": {"x": p.clone()}, "descriptions": {"d": "x"}}), "tools.pins names x, which tools.allow does not list"),
    ];
    for (tools, want) in cases {
        let (s, body) = put(&a, "bad", &manifest("bad", Some(tools.clone()))).await;
        assert_eq!(s, 400, "{tools}: {body}");
        assert_eq!((body["code"].as_str(), body["message"].as_str(), body["field"].as_str()), (Some("invalid_manifest"), Some(want), Some("tools")), "{body}");
    }
    // Schema violations are plain 400s: unknown member, bad pin, duplicate allow, over-long description, wildcard.
    for tools in [
        json!({"deny": ["a"]}), json!({"pins": {"a": "ZZ"}}), json!({"allow": ["a", "a"]}), json!({"descriptions": {"a": "x".repeat(2049)}}), json!({"allow": ["*"]}),
    ] {
        let (s, body) = put(&a, "bad", &manifest("bad", Some(tools.clone()))).await;
        assert_eq!(s, 400, "{tools}: {body}");
    }
    let (s, _) = get_json(&a, "/admin/registry/capabilities/bad").await;
    assert_eq!(s, 404, "nothing was stored by a refused PUT");
}

#[tokio::test]
async fn always_on_warnings_name_approval_and_parallel_items_that_allow_excludes() {
    let a = admin().await;
    let mut m = manifest("toolcap", Some(json!({"allow": ["a"]})));
    m["approval_tools"] = json!(["a", "b", "*"]);
    m["parallel_tools"] = json!(["c"]);
    let (s, body) = put(&a, "toolcap", &m).await;
    assert_eq!(s, 201, "{body}");
    let w = warnings(&body);
    assert!(w.contains(&"approval_tools item b names a tool that tools.allow excludes".to_string()), "{w:?}");
    assert!(w.contains(&"parallel_tools item c names a tool that tools.allow excludes".to_string()), "{w:?}");
    assert!(!w.iter().any(|x| x.contains("approval_tools item a") || x.contains("approval_tools item *")), "{w:?}");
}

#[tokio::test]
async fn warnings_come_from_the_surface_stored_before_the_put_and_a_second_put_before_a_probe_has_none() {
    let a = admin().await;
    let (s, _) = put(&a, "toolcap", &manifest("toolcap", None)).await;
    assert_eq!(s, 201);
    // A probe has recorded the server's listing.
    let real = "b".repeat(64);
    capability_health::upsert(&a.pool, &health_row("toolcap")).await.unwrap();
    let surface = json!({"partial": false, "tools": [
        {"name": "echo", "sha256": real, "status": "admitted", "reason": null, "description": "Echo."},
        {"name": "rich", "sha256": real, "status": "dropped", "reason": "not_allowed", "description": "Rich."}
    ]});
    capability_health::write_tool_surface(&a.pool, "toolcap", &surface).await.unwrap();
    let t = json!({"allow": ["echo", "gone", "missing", "nope"], "pins": {"echo": "a".repeat(64), "missing": "a".repeat(64)}, "descriptions": {"nope": "x"}});
    let (s, body) = put(&a, "toolcap", &manifest("toolcap", Some(t.clone()))).await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(
        warnings(&body),
        vec![
            "tools.allow names gone, which the last listing does not contain".to_string(),
            "tools.allow names missing, which the last listing does not contain".to_string(),
            "tools.allow names nope, which the last listing does not contain".to_string(),
            format!("tools.pins.echo does not match the last listing ({real})"),
            "tools.pins.missing names a tool the last listing does not contain".to_string(),
            "tools.descriptions.nope names a tool the last listing does not contain".to_string(),
        ]
    );
    // The PUT cleared the surface (the manifest changed): a second changed PUT before the next probe sees none.
    assert!(capability_health::get_tool_surface(&a.pool, "toolcap").await.unwrap().is_none());
    let mut t2 = t.clone();
    t2["allow"] = json!(["echo", "gone", "missing", "nope", "more"]);
    let (s, body) = put(&a, "toolcap", &manifest("toolcap", Some(t2))).await;
    assert_eq!(s, 200, "{body}");
    assert!(warnings(&body).is_empty(), "accepted limit, pinned here: {body}");
}

#[tokio::test]
async fn a_partial_surface_produces_no_warnings() {
    let a = admin().await;
    put(&a, "toolcap", &manifest("toolcap", None)).await;
    let tools = Some(json!({"allow": ["gone"]}));
    // Positive control: the same PUT against a complete surface that lacks `gone` warns. A changed PUT clears the surface, so each
    // PUT is preceded by seeding the health row and the surface (write_tool_surface returns Some only when the row exists).
    capability_health::upsert(&a.pool, &health_row("toolcap")).await.unwrap();
    let stored = capability_health::write_tool_surface(&a.pool, "toolcap", &json!({"partial": false, "tools": []})).await.unwrap();
    assert!(stored.is_some(), "the surface was stored");
    let (s, body) = put(&a, "toolcap", &manifest("toolcap", tools.clone())).await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(warnings(&body), vec!["tools.allow names gone, which the last listing does not contain".to_string()], "{body}");
    // Same PUT shape against a partial surface: no warnings. Change the manifest so the put is not an identical re-apply.
    capability_health::upsert(&a.pool, &health_row("toolcap")).await.unwrap();
    let stored = capability_health::write_tool_surface(&a.pool, "toolcap", &json!({"partial": true, "tools": []})).await.unwrap();
    assert!(stored.is_some(), "the surface was stored");
    let (s, body) = put(&a, "toolcap", &manifest("toolcap", Some(json!({"allow": ["gone", "other"]})))).await;
    assert_eq!(s, 200, "{body}");
    assert!(warnings(&body).is_empty(), "{body}");
}

#[tokio::test]
async fn a_tools_only_put_resets_health_and_an_identical_reapply_does_not() {
    let a = admin().await;
    let t = json!({"allow": ["echo"]});
    put(&a, "toolcap", &manifest("toolcap", Some(t.clone()))).await;
    capability_health::upsert(&a.pool, &health_row("toolcap")).await.unwrap();
    let (s, _) = put(&a, "toolcap", &manifest("toolcap", Some(t.clone()))).await;
    assert_eq!(s, 200);
    assert!(capability_health::get(&a.pool, "toolcap").await.unwrap().is_some(), "an identical re-apply keeps health");
    let (_, got) = get_json(&a, "/admin/registry/capabilities/toolcap").await;
    assert_eq!(got["health"]["status"], "healthy");
    let (s, _) = put(&a, "toolcap", &manifest("toolcap", Some(json!({"allow": ["echo", "rich"]})))).await;
    assert_eq!(s, 200);
    assert!(capability_health::get(&a.pool, "toolcap").await.unwrap().is_none(), "a tools-only change resets health");
    let (_, got) = get_json(&a, "/admin/registry/capabilities/toolcap").await;
    assert_eq!(got["health"]["status"], "unknown");
}

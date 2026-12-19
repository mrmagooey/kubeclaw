//! `GET /admin/registry/capabilities/:name/tools` (docs/specs/2026-11-09-v2-capability-tools.md section 8).

mod common;

use chrono::Utc;
use common::admin_http::{admin, admin_with, get_json, manifest, put};
use kubeclaw_store::capability_health::{self, HealthRow};
use serde_json::{json, Value};

fn health_row(name: &str) -> HealthRow {
    HealthRow { name: name.into(), status: "healthy".into(), consecutive_failures: 0, last_ok_at: Some(Utc::now()), last_checked_at: Some(Utc::now()), last_error: None, seq: 1, writer: None, updated_at: Utc::now() }
}

#[tokio::test]
async fn an_unknown_capability_is_404_not_found() {
    let a = admin().await;
    let (s, body) = get_json(&a, "/admin/registry/capabilities/nope/tools").await;
    assert_eq!(s, 404, "{body}");
    assert_eq!(body["code"], "not_found");
}

#[tokio::test]
async fn a_known_capability_without_a_surface_answers_the_empty_shape() {
    let a = admin().await;
    put(&a, "toolcap", &manifest("toolcap", None)).await;
    let (s, body) = get_json(&a, "/admin/registry/capabilities/toolcap/tools").await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(body, json!({"checked_at": null, "changed_at": null, "partial": false, "tools": []}));
    // A health row without a surface (probed, nothing recorded yet) is the same empty shape, with the advisory checked_at.
    capability_health::upsert(&a.pool, &health_row("toolcap")).await.unwrap();
    let (_, body) = get_json(&a, "/admin/registry/capabilities/toolcap/tools").await;
    assert_eq!((body["changed_at"].clone(), body["partial"].clone(), body["tools"].clone()), (Value::Null, json!(false), json!([])));
    assert!(body["checked_at"].is_string(), "checked_at is last_ok_at and may be non-null while the surface is null: {body}");
}

#[tokio::test]
async fn a_recorded_surface_is_served_with_both_timestamps() {
    let a = admin().await;
    put(&a, "toolcap", &manifest("toolcap", None)).await;
    capability_health::upsert(&a.pool, &health_row("toolcap")).await.unwrap();
    let sha = "c".repeat(64);
    let surface = json!({"partial": true, "tools": [
        {"name": "echo", "sha256": sha, "status": "admitted", "reason": null, "description": "Echo the text back.", "title": "Echo", "annotations": {"readOnlyHint": true}},
        {"name": "sleep", "sha256": sha, "status": "dropped", "reason": "not_allowed", "description": "...", "title": null, "annotations": null}
    ]});
    capability_health::write_tool_surface(&a.pool, "toolcap", &surface).await.unwrap();
    let (s, body) = get_json(&a, "/admin/registry/capabilities/toolcap/tools").await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(body["partial"], true);
    assert_eq!(body["tools"], surface["tools"]);
    for k in ["checked_at", "changed_at"] {
        let ts = body[k].as_str().unwrap_or_else(|| panic!("{k}: {body}"));
        assert!(ts.ends_with('Z') && ts.len() == 24, "RFC 3339 UTC milliseconds: {ts}");
    }
}

/// A surface recorded before `title` and `annotations` existed is served with both as null (they are always present in the view).
#[tokio::test]
async fn a_surface_recorded_without_title_and_annotations_serves_them_as_null() {
    let a = admin().await;
    put(&a, "toolcap", &manifest("toolcap", None)).await;
    capability_health::upsert(&a.pool, &health_row("toolcap")).await.unwrap();
    let old = json!({"partial": false, "tools": [{"name": "echo", "sha256": "d".repeat(64), "status": "admitted", "reason": null, "description": "Echo."}]});
    capability_health::write_tool_surface(&a.pool, "toolcap", &old).await.unwrap();
    let (s, body) = get_json(&a, "/admin/registry/capabilities/toolcap/tools").await;
    assert_eq!(s, 200, "{body}");
    assert_eq!((&body["tools"][0]["title"], &body["tools"][0]["annotations"]), (&Value::Null, &Value::Null), "{body}");
}

#[tokio::test]
async fn a_damaged_stored_surface_is_served_empty_not_a_500() {
    let a = admin().await;
    put(&a, "toolcap", &manifest("toolcap", None)).await;
    capability_health::upsert(&a.pool, &health_row("toolcap")).await.unwrap();
    sqlx::query("UPDATE capability_health SET tool_surface = '\"junk\"'::jsonb, tool_surface_changed_at = now() WHERE name = 'toolcap'").execute(&a.pool).await.unwrap();
    let (s, body) = get_json(&a, "/admin/registry/capabilities/toolcap/tools").await;
    assert_eq!((s, &body["tools"], &body["partial"]), (200, &json!([]), &json!(false)), "{body}");
}

#[tokio::test]
async fn the_endpoint_needs_the_capabilities_read_grant() {
    let a = admin_with(&[("read", "admin:users")]).await;
    let (s, _) = get_json(&a, "/admin/registry/capabilities/toolcap/tools").await;
    assert_eq!(s, 403, "an admin without admin:capabilities is refused before the lookup");
    let r = reqwest::Client::new().get(format!("http://{}/admin/registry/capabilities/toolcap/tools", a.addr)).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 401, "no token");
    let reader = admin_with(&[("read", "admin:capabilities")]).await;
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks) VALUES ('toolcap', $1, 'http://toolcap.test/mcp', '{}', '{}')")
        .bind(format!("registry.example/toolcap@sha256:{}", "0".repeat(64)))
        .execute(&reader.pool)
        .await
        .unwrap();
    let (s, _) = get_json(&reader, "/admin/registry/capabilities/toolcap/tools").await;
    assert_eq!(s, 200, "read is enough");
}

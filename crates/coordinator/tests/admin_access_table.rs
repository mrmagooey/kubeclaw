//! The admin access table (spec 2026-11-29-v2-central-admin-authz, A8): every route in
//! `kubeclaw_coordinator::admin::route_table()` is exercised against the real admin router.

mod common;

use common::{grant_role, http_login, spawn_admin_server};
use kubeclaw_coordinator::admin::access::Access;
use kubeclaw_coordinator::admin::grants::ADMIN_RESOURCES;
use kubeclaw_coordinator::admin::{route_table, RouteSpec};
use reqwest::Method;
use std::collections::BTreeSet;

const PW: &str = "correct-horse-battery-22";

/// A concrete path for a route template: `:id`-like segments get the nil UUID, others `x`.
fn concrete_path(template: &str) -> String {
    template
        .split('/')
        .map(|seg| match seg.strip_prefix(':') {
            Some("id" | "turn_id") => "00000000-0000-0000-0000-000000000000".to_string(),
            Some(_) => "x".to_string(),
            None => seg.to_string(),
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn method_of(spec: &RouteSpec) -> Method {
    Method::from_bytes(spec.method.as_str().as_bytes()).unwrap()
}

/// Sends `spec`'s method to its concrete path, with an empty JSON body on body-carrying methods.
async fn call(
    http: &reqwest::Client,
    addr: std::net::SocketAddr,
    spec: &RouteSpec,
    token: Option<&str>,
) -> reqwest::Response {
    let url = format!("http://{addr}{}", concrete_path(spec.path));
    let mut req = http.request(method_of(spec), url);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    if matches!(spec.method.as_str(), "POST" | "PUT" | "PATCH") {
        req = req.json(&serde_json::json!({}));
    }
    req.send().await.unwrap()
}

struct World {
    addr: std::net::SocketAddr,
    http: reqwest::Client,
    admin: String,
    /// An active user holding no grants at all.
    plain: String,
    plain_id: uuid::Uuid,
    pool: sqlx::PgPool,
    _guard: kubeclaw_test_support::Guard,
}

async fn world() -> World {
    use argon2::password_hash::rand_core::OsRng;
    use argon2::password_hash::{PasswordHasher, SaltString};
    let (pool, guard) = kubeclaw_test_support::fresh_db().await;
    let salt = SaltString::generate(&mut OsRng);
    let hash = argon2::Argon2::default()
        .hash_password(PW.as_bytes(), &salt)
        .unwrap()
        .to_string();
    let id: uuid::Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ('root', 'active', $1) RETURNING id"#,
    )
    .bind(&hash)
    .fetch_one(&pool)
    .await
    .unwrap();
    grant_role(&pool, "user", &id.to_string(), "admin", "admin:*").await;
    let plain_id: uuid::Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ('plain', 'active', $1) RETURNING id"#,
    )
    .bind(&hash)
    .fetch_one(&pool)
    .await
    .unwrap();
    let addr = spawn_admin_server(pool.clone()).await;
    World {
        addr,
        http: reqwest::Client::new(),
        admin: http_login(addr, "root", PW).await,
        plain: http_login(addr, "plain", PW).await,
        plain_id,
        pool,
        _guard: guard,
    }
}

#[test]
fn the_table_has_no_duplicates_and_includes_the_v1_routes() {
    let table = route_table();
    let mut seen = BTreeSet::new();
    for s in &table {
        assert!(
            seen.insert((s.method.to_string(), s.path)),
            "duplicate {} {}",
            s.method,
            s.path
        );
    }
    for (m, p) in [
        ("GET", "/v1/approvals"),
        ("GET", "/v1/approvals/:id"),
        ("POST", "/v1/approvals/:id/decision"),
        ("GET", "/v1/approval-events"),
        ("GET", "/v1/activity/turns"),
        ("GET", "/v1/activity/turns/:turn_id"),
        ("GET", "/v1/activity/events"),
        ("GET", "/v1/access-grants"),
        ("GET", "/v1/delegated/users"),
        ("GET", "/v1/delegated/approvals"),
        ("GET", "/v1/delegated/approvals/:id"),
        ("GET", "/v1/delegated/approval-events"),
        ("POST", "/v1/delegated/approvals/:id/decision"),
        ("GET", "/v1/delegated/activity/turns"),
        ("GET", "/v1/delegated/activity/events"),
        ("GET", "/v1/delegated/runs"),
        ("GET", "/v1/delegated/runs/:id"),
        ("GET", "/v1/delegated/audit"),
        ("GET", "/admin/access-grants"),
        ("POST", "/admin/access-grants"),
        ("DELETE", "/admin/access-grants/:id"),
        ("PUT", "/admin/users/:username/integration"),
    ] {
        assert!(seen.contains(&(m.to_string(), p)), "table lacks {m} {p}");
    }
    let public: Vec<_> = table
        .iter()
        .filter(|s| s.access == Access::Public)
        .collect();
    assert_eq!(public.len(), 1);
    assert_eq!(public[0].path, "/v1/session");
}

/// The audit export and the post-restore orphan routes (docs/specs/2026-12-01-v2-data-governance.md 7.1, 9.4) are in the table with their grants.
#[test]
fn the_data_governance_routes_carry_their_grants() {
    use kubeclaw_policy::Verb;
    let table = route_table();
    for (m, p, resource, verb) in [
        ("GET", "/admin/audit/authz/export", "admin:audit", Verb::Read),
        ("GET", "/admin/exports", "admin:exports", Verb::Read),
        ("GET", "/admin/exports/:id", "admin:exports", Verb::Read),
        ("GET", "/admin/exports/:id/content", "admin:exports", Verb::Read),
        ("DELETE", "/admin/exports/:id", "admin:exports", Verb::Admin),
        ("GET", "/admin/volume-orphans", "admin:volumes", Verb::Read),
        ("POST", "/admin/volume-orphans/release", "admin:volumes", Verb::Admin),
    ] {
        let s = table.iter().find(|s| s.method.as_str() == m && s.path == p).unwrap_or_else(|| panic!("table lacks {m} {p}"));
        assert_eq!(s.access, Access::Grant { resource, verb }, "{m} {p}");
    }
}

#[tokio::test]
async fn every_non_public_route_answers_401_without_credentials() {
    let w = world().await;
    for spec in route_table().iter().filter(|s| s.access != Access::Public) {
        let r = call(&w.http, w.addr, spec, None).await;
        assert_eq!(r.status(), 401, "{} {}", spec.method, spec.path);
    }
}

#[tokio::test]
async fn every_route_is_served_for_a_superuser() {
    let w = world().await;
    // Logout revokes the session, so it goes last.
    let mut table = route_table();
    table.sort_by_key(|s| s.method == "DELETE" && s.path == "/v1/session");
    for spec in &table {
        let token = (spec.access != Access::Public).then_some(w.admin.as_str());
        let r = call(&w.http, w.addr, spec, token).await;
        let status = r.status();
        assert_ne!(status, 405, "{} {} is not served", spec.method, spec.path);
        if status == 404 {
            let text = r.text().await.unwrap();
            let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_else(|_| {
                panic!(
                    "{} {}: unrouted 404 (body {text:?})",
                    spec.method, spec.path
                )
            });
            assert!(
                v["code"].is_string(),
                "{} {}: 404 is not an AdminError: {text}",
                spec.method,
                spec.path
            );
        }
    }
}

#[tokio::test]
async fn unknown_paths_are_404_and_unlisted_methods_are_405_with_allow() {
    let w = world().await;
    let r = w
        .http
        .get(format!("http://{}/admin/nope", w.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    let r = w
        .http
        .get(format!("http://{}/nope", w.addr))
        .bearer_auth(&w.admin)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    for token in [None, Some(w.admin.as_str())] {
        let mut req = w.http.patch(format!("http://{}/admin/users", w.addr));
        if let Some(t) = token {
            req = req.bearer_auth(t);
        }
        let r = req.send().await.unwrap();
        assert_eq!(r.status(), 405);
        let allow = r
            .headers()
            .get("allow")
            .expect("Allow header")
            .to_str()
            .unwrap()
            .to_string();
        for m in ["GET", "POST"] {
            assert!(allow.contains(m), "Allow {allow:?} lacks {m}");
        }
    }
    // /healthz stays outside the access middleware.
    let r = w
        .http
        .get(format!("http://{}/healthz", w.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
}

// ---------- A8.2, A8.4, A8.5, A8.6 ----------

type Route = (&'static str, &'static str);

/// Grant routes whose handler makes a second authorize call after the middleware's one: the mandatory-scope role check
/// (`admin:roles`, registry capabilities put and delete; channel instance put and delete when an OIDC override is involved) and the volume-class check (`admin:volumes`, only when the manifest names
/// volume classes: registry tools and sandboxes put). A principal with no grants never gets that far.
const SECOND_CHECK_ROUTES: &[Route] = &[
    ("PUT", "/admin/registry/capabilities/:name"),
    ("DELETE", "/admin/registry/capabilities/:name"),
    ("PUT", "/admin/registry/tools/:name"),
    ("PUT", "/admin/sandboxes/:name"),
    // `admin:roles` too, whenever the body or the stored instance carries an `oidc` override.
    ("PUT", "/admin/channel-instances/:id"),
    ("DELETE", "/admin/channel-instances/:id"),
    // `read admin:roles` in the table; the handler also needs `read admin:users` and `read admin:groups` (and the two channel reads with a channel).
    ("GET", "/admin/users/:username/effective-permissions"),
    ("POST", "/admin/authz/check"),
    // Same reads as the effective-permissions report (the answer shows which user holds which role); the delegates part adds an optional
    // `read admin:access_grants` whose denial is not a refusal.
    ("GET", "/admin/users/:username/watchers"),
    // `read admin:tasks` in the table; the handler also needs `read admin:agent_runs`, checked before any row is read.
    ("GET", "/admin/tasks/:id/tree"),
];

/// Authenticated routes whose handler enforces a rule of its own.
const HANDLER_ENFORCED: &[Route] = &[
    ("GET", "/v1/api-keys"),
    ("POST", "/v1/api-keys"),
    ("GET", "/v1/api-keys/:id"),
    ("DELETE", "/v1/api-keys/:id"),
    ("POST", "/v1/password"),
    ("GET", "/v1/approvals"),
    ("GET", "/v1/approvals/:id"),
    ("POST", "/v1/approvals/:id/decision"),
    ("GET", "/v1/approval-events"),
    ("GET", "/v1/notice-grants"),
    ("GET", "/v1/exports"),
    ("GET", "/v1/exports/:id"),
    ("GET", "/v1/exports/:id/content"),
    ("DELETE", "/v1/notice-grants"),
    ("DELETE", "/v1/notice-grants/:capability"),
    ("POST", "/v1/agent-runs"),
    ("GET", "/v1/agent-runs"),
    ("GET", "/v1/agent-runs/:id"),
    ("GET", "/v1/agent-runs/:id/approval"),
    ("GET", "/v1/agent-runs/:id/events"),
    ("POST", "/v1/agent-runs/:id/cancel"),
    ("DELETE", "/v1/agent-runs/:id"),
    ("GET", "/v1/tools"),
    ("GET", "/v1/agent-profiles"),
    ("POST", "/v1/tool-calls"),
    ("GET", "/v1/tool-calls"),
    ("GET", "/v1/tool-calls/:id"),
    ("GET", "/v1/tool-calls/:id/approval"),
    ("GET", "/v1/tool-calls/:id/events"),
    ("POST", "/v1/tool-calls/:id/cancel"),
    ("DELETE", "/v1/tool-calls/:id"),
    ("GET", "/v1/activity/turns"),
    ("GET", "/v1/activity/turns/:turn_id"),
    ("GET", "/v1/activity/events"),
    ("GET", "/v1/access-grants"),
    ("GET", "/v1/usage"),
    ("GET", "/v1/delegated/users"),
    ("GET", "/v1/delegated/usage"),
    ("GET", "/v1/delegated/approvals"),
    ("GET", "/v1/delegated/approvals/:id"),
    ("GET", "/v1/delegated/approval-events"),
    ("GET", "/v1/delegated/activity/turns"),
    ("POST", "/v1/delegated/approvals/:id/decision"),
    ("GET", "/v1/delegated/activity/events"),
    ("GET", "/v1/delegated/runs"),
    ("GET", "/v1/delegated/runs/:id"),
    ("GET", "/v1/delegated/audit"),
];

/// Any valid credential and nothing else.
const PLAIN_AUTHENTICATED: &[Route] = &[("DELETE", "/v1/session"), ("GET", "/v1/session"), ("GET", "/v1/audit"), ("GET", "/v1/openapi.json")];

fn routes_where(f: impl Fn(&Access) -> bool) -> BTreeSet<Route> {
    let table: &'static [RouteSpec] = Box::leak(route_table().into_boxed_slice());
    table
        .iter()
        .filter(|s| f(&s.access))
        .map(|s| (s.method.as_str(), s.path))
        .collect()
}

#[test]
fn access_kinds_match_the_pinned_sets() {
    let handler_enforced = routes_where(|a| matches!(a, Access::Authenticated { handler_enforced: Some(_) }));
    assert_eq!(handler_enforced, HANDLER_ENFORCED.iter().copied().collect::<BTreeSet<_>>());
    let plain = routes_where(|a| matches!(a, Access::Authenticated { handler_enforced: None }));
    assert_eq!(plain, PLAIN_AUTHENTICATED.iter().copied().collect::<BTreeSet<_>>());
    assert_eq!(routes_where(|a| *a == Access::Public), BTreeSet::from([("POST", "/v1/session")]));
    let grants = routes_where(|a| matches!(a, Access::Grant { .. }));
    for r in SECOND_CHECK_ROUTES {
        assert!(grants.contains(r), "{r:?} is not a Grant route");
    }
    for s in route_table() {
        if let Access::Authenticated { handler_enforced: Some(why) } = s.access {
            assert!(!why.to_lowercase().contains("migration"), "{} {}: {why}", s.method, s.path);
        }
    }
}

#[test]
fn every_grant_resource_is_a_canonical_admin_resource() {
    for s in route_table() {
        if let Access::Grant { resource, .. } = s.access {
            let name = resource.strip_prefix("admin:").unwrap_or_else(|| panic!("{} {}: {resource}", s.method, s.path));
            assert!(ADMIN_RESOURCES.contains(&name), "{} {}: `{resource}` is not canonical", s.method, s.path);
        }
    }
}

type AuditRow = (String, String, String, Option<String>, Option<String>, Option<uuid::Uuid>);

async fn audit_rows(w: &World) -> Vec<AuditRow> {
    sqlx::query_as(
        "SELECT resource, verb, verdict, via, rationale, agent_run_id FROM authz_audit WHERE principal = $1 ORDER BY id",
    )
    .bind(w.plain_id)
    .fetch_all(&w.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_principal_without_grants_is_refused_with_one_audit_row_on_every_grant_route() {
    let w = world().await;
    let mut checked = 0;
    for spec in route_table() {
        let Access::Grant { resource, verb } = spec.access else { continue };
        let verb = if verb == kubeclaw_policy::Verb::Read { "read" } else { "admin" };
        let before = audit_rows(&w).await.len();
        let r = call(&w.http, w.addr, &spec, Some(&w.plain)).await;
        let label = format!("{} {}", spec.method, spec.path);
        assert_eq!(r.status(), 403, "{label}");
        let body: serde_json::Value = r.json().await.unwrap();
        assert_eq!(body["code"], "forbidden", "{label}: {body}");
        assert_eq!(body["required_permission"], resource, "{label}");
        assert_eq!(body["required_verb"], verb, "{label}");
        assert_eq!(body["message"], format!("this operation requires the `{verb} {resource}` permission"), "{label}");
        let rows = audit_rows(&w).await;
        assert_eq!(rows.len(), before + 1, "{label}: exactly one new audit row (second-check routes included: the middleware refuses first)");
        assert_eq!(
            rows.last().unwrap(),
            &(resource.to_string(), verb.to_string(), "deny".to_string(), None, None, None),
            "{label}"
        );
        checked += 1;
    }
    assert!(checked > 100, "only {checked} grant routes");
}

#[tokio::test]
async fn authorization_precedes_validation_on_grant_routes() {
    let w = world().await;
    let raw = |method: Method, path: &str, body: &'static str| {
        w.http
            .request(method, format!("http://{}{path}", w.addr))
            .bearer_auth(&w.plain)
            .header("content-type", "application/json")
            .body(body)
            .send()
    };
    for (m, p) in [(Method::POST, "/admin/users"), (Method::PUT, "/admin/registry/tools/x")] {
        for body in ["{}", "{not json", "[]"] {
            let r = raw(m.clone(), p, body).await.unwrap();
            assert_eq!(r.status(), 403, "{m} {p} body {body}");
        }
    }
    // A bad query on a Grant route too.
    let r = w
        .http
        .get(format!("http://{}/admin/users?limit=abc", w.addr))
        .bearer_auth(&w.plain)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
}

#[tokio::test]
async fn handler_enforced_and_plain_authenticated_routes_keep_their_ordering() {
    let w = world().await;
    // Handler-enforced: a valid session reaches the handler, whose own validation then answers 400.
    for q in ["state=bogus", "limit=abc"] {
        let r = w
            .http
            .get(format!("http://{}/v1/approvals?{q}", w.addr))
            .bearer_auth(&w.plain)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "/v1/approvals?{q}");
    }
    let r = w
        .http
        .post(format!("http://{}/v1/approvals/{}/decision", w.addr, "00000000-0000-0000-0000-000000000000"))
        .bearer_auth(&w.plain)
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400, "an invalid decision body is still a 400 for a valid session");
    // The caller's own key route is handler-enforced: a valid session reaches the body extractor, so a malformed body is a 400.
    let r = w
        .http
        .post(format!("http://{}/v1/api-keys", w.addr))
        .bearer_auth(&w.plain)
        .header("content-type", "application/json")
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400, "the body extractor runs on the own-keys route");
    // The operator key route is a Grant route (`admin admin:users`): without the grant it is 403 before the body is read.
    let r = w
        .http
        .post(format!("http://{}/admin/users/root/api-keys", w.addr))
        .bearer_auth(&w.plain)
        .header("content-type", "application/json")
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403, "the grant comes before the body on the operator key route");
    // Plain Authenticated: a valid session is served, and an unknown parameter is refused after authentication (never before it).
    let r = w
        .http
        .get(format!("http://{}/v1/session", w.addr))
        .bearer_auth(&w.plain)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let r = w
        .http
        .get(format!("http://{}/v1/session?bogus=1", w.addr))
        .bearer_auth(&w.plain)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    // A route that takes no body refuses one (the session stays valid).
    let r = w
        .http
        .delete(format!("http://{}/v1/session", w.addr))
        .bearer_auth(&w.plain)
        .header("content-type", "application/json")
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let r = w
        .http
        .delete(format!("http://{}/v1/session", w.addr))
        .bearer_auth(&w.plain)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
}

#[tokio::test]
async fn head_is_authorized_like_get() {
    let w = world().await;
    let url = format!("http://{}/admin/users", w.addr);
    let r = w.http.head(&url).send().await.unwrap();
    assert_eq!(r.status(), 401, "an unauthenticated HEAD is never served");
    let r = w.http.head(&url).bearer_auth(&w.plain).send().await.unwrap();
    assert_eq!(r.status(), 403, "HEAD needs the grant GET needs");
    let r = w.http.head(&url).bearer_auth(&w.admin).send().await.unwrap();
    assert_eq!(r.status(), 200, "axum answers HEAD from the GET handler");
}

#[tokio::test]
async fn an_unauthenticated_malformed_request_to_a_handler_enforced_route_is_401() {
    let w = world().await;
    let r = w
        .http
        .get(format!("http://{}/v1/approvals?status=bogus", w.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let r = w
        .http
        .post(format!("http://{}/admin/users/x/api-keys", w.addr))
        .header("content-type", "application/json")
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    // A plain Authenticated route too.
    let r = w
        .http
        .delete(format!("http://{}/v1/session", w.addr))
        .header("content-type", "application/json")
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
}

/// Convention 1 (docs/specs/2026-12-06-v2-api-consistency.md, `docs/ADMIN-API.md` "Prefixes"): `/admin/*` needs an `admin:<resource>` grant;
/// `/v1/*` serves the caller's own data, or data delegated to the caller, and never needs an `admin:*` grant; nothing user-facing lives
/// outside `/v1`. Probes (`/healthz`, `/readyz`) are the only unprefixed routes and are not part of the route table.
const PROBES: &[&str] = &[];
/// Routes that break the rule on purpose, each with its reason. Empty: cycle C moved the last one.
const PREFIX_EXCEPTIONS: &[(&str, &str, &str)] = &[];

#[test]
fn every_route_is_under_admin_or_v1_and_the_prefix_decides_the_access_class() {
    let mut offences = Vec::new();
    for s in route_table() {
        let key = (s.method.as_str().to_string(), s.path.to_string());
        if PREFIX_EXCEPTIONS.iter().any(|(m, p, _)| (*m, *p) == (key.0.as_str(), key.1.as_str())) {
            continue;
        }
        let admin_grant = matches!(s.access, Access::Grant { resource, .. } if resource.starts_with("admin:"));
        let any_grant = matches!(s.access, Access::Grant { .. });
        if s.path.starts_with("/admin/") {
            if !admin_grant {
                offences.push(format!("{} {}: an /admin route without an admin:* grant ({:?})", s.method, s.path, s.access));
            }
        } else if s.path.starts_with("/v1/") {
            if any_grant {
                offences.push(format!("{} {}: a /v1 route that needs a grant ({:?})", s.method, s.path, s.access));
            }
        } else if !PROBES.contains(&s.path) {
            offences.push(format!("{} {}: neither /admin nor /v1 nor a probe", s.method, s.path));
        }
    }
    assert!(offences.is_empty(), "convention 1 is broken:\n{}", offences.join("\n"));
    for (m, p, why) in PREFIX_EXCEPTIONS {
        assert!(route_table().iter().any(|s| s.method.as_str() == *m && s.path == *p), "stale exception {m} {p}: {why}");
    }
}

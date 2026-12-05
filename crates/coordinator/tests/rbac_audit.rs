//! RBAC mutations in `authz_audit` (docs/reviews/2026-12-06-rbac-review-triage.md F3, F5, N2): every role, binding, group, user and
//! identity change made through the admin API leaves one detail row (verb `admin`, verdict `allow`, via `admin`) naming what changed,
//! and every escalation-guard refusal leaves one deny row; role PUT needs dominance over the old set too.

mod common;

use common::{grant_role, http_login, spawn_admin_server_tuned};
use reqwest::Method;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const PW: &str = "correct-horse-battery-22";

struct W {
    addr: std::net::SocketAddr,
    pool: PgPool,
    root: String,
    root_id: Uuid,
    _guard: kubeclaw_test_support::Guard,
}

async fn add_user(pool: &PgPool, name: &str) -> Uuid {
    use argon2::password_hash::rand_core::OsRng;
    use argon2::password_hash::{PasswordHasher, SaltString};
    let hash = argon2::Argon2::default()
        .hash_password(PW.as_bytes(), &SaltString::generate(&mut OsRng))
        .unwrap()
        .to_string();
    sqlx::query_scalar(r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2) RETURNING id"#)
        .bind(name)
        .bind(hash)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn world() -> W {
    let (pool, guard) = kubeclaw_test_support::fresh_db().await;
    let root_id = add_user(&pool, "root").await;
    grant_role(&pool, "user", &root_id.to_string(), "admin", "admin:*").await;
    add_user(&pool, "alice").await;
    let turns = std::sync::Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default());
    let addr = spawn_admin_server_tuned(pool.clone(), turns, |s| s).await;
    W {
        addr,
        pool,
        root: http_login(addr, "root", PW).await,
        root_id,
        _guard: guard,
    }
}

impl W {
    async fn call(&self, m: Method, path: &str, token: &str, body: Option<Value>) -> (u16, Value) {
        let mut r = reqwest::Client::new()
            .request(m, format!("http://{}{path}", self.addr))
            .bearer_auth(token);
        if let Some(b) = body {
            r = r.json(&b);
        }
        let resp = r.send().await.unwrap();
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn ok(&self, m: Method, path: &str, body: Option<Value>) {
        let (s, v) = self.call(m, path, &self.root, body).await;
        assert!((200..300).contains(&s), "{path}: {s} {v}");
    }

    /// `(resource, reason)` of the detail rows of `actor` with `verdict`, oldest first (the access middleware's own coarse rows on
    /// `admin:<x>` resources and the old-style status rows are left out: they carry no via).
    async fn rows(&self, actor: Uuid, verdict: &str) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT resource, reason FROM authz_audit WHERE principal = $1 AND verdict = $2 AND verb = 'admin' AND via = 'admin' \
             AND resource NOT LIKE 'admin:%' ORDER BY id",
        )
        .bind(actor)
        .bind(verdict)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }
}

fn has(rows: &[(String, String)], resource: &str, reason_part: &str) -> bool {
    rows.iter()
        .any(|(r, why)| r == resource && why.contains(reason_part))
}

/// F3: each mutation writes exactly the detail row naming it.
#[tokio::test]
async fn every_rbac_mutation_writes_a_detail_row_naming_what_changed() {
    let w = world().await;
    let perms = json!({"permissions": [{"verb": "invoke", "resource": "tool:x"}]});
    w.ok(Method::PUT, "/admin/roles/ops", Some(perms)).await;
    let perms2 = json!({"permissions": [{"verb": "invoke", "resource": "tool:y"}]});
    w.ok(Method::PUT, "/admin/roles/ops", Some(perms2)).await;
    w.ok(
        Method::POST,
        "/admin/users",
        Some(json!({"username": "bob", "password": PW})),
    )
    .await;
    w.ok(
        Method::POST,
        "/admin/users/bob/password",
        Some(json!({"password": "another-horse-battery-33"})),
    )
    .await;
    let bind = json!({"role": "ops", "subject_kind": "user", "subject": "bob"});
    w.ok(Method::POST, "/admin/bindings", Some(bind)).await;
    w.ok(Method::DELETE, "/admin/bindings/ops/user/bob", None)
        .await;
    w.ok(Method::POST, "/admin/groups", Some(json!({"name": "team"})))
        .await;
    w.ok(Method::PUT, "/admin/groups/team/members/bob", None)
        .await;
    w.ok(Method::DELETE, "/admin/groups/team/members/bob", None)
        .await;
    w.ok(Method::DELETE, "/admin/groups/team", None).await;
    let link = json!({"provider": "channel:irc-a", "subject": "bobnick", "username": "bob"});
    w.ok(Method::POST, "/admin/identities", Some(link)).await;
    w.ok(
        Method::DELETE,
        "/admin/identities/channel%3Airc-a/bobnick",
        None,
    )
    .await;
    w.ok(Method::DELETE, "/admin/roles/ops", None).await;

    let rows = w.rows(w.root_id, "allow").await;
    let expect = [
        ("role:ops", "role put: created; new=[invoke tool:x]"),
        (
            "role:ops",
            "role put: updated; old=[invoke tool:x] new=[invoke tool:y]",
        ),
        ("user:bob", "user create: password=set"),
        ("user:bob", "password set"),
        (
            "binding:ops/user/bob",
            "binding create; permissions=[invoke tool:y]",
        ),
        ("binding:ops/user/bob", "binding delete"),
        ("group:team", "group create"),
        ("group:team", "member add: user=bob"),
        ("group:team", "member remove: user=bob"),
        ("group:team", "group delete"),
        ("identity:channel:irc-a/bobnick", "identity link: user=bob"),
        (
            "identity:channel:irc-a/bobnick",
            "identity unlink: user_id=",
        ),
        ("role:ops", "role delete; permissions=[invoke tool:y]"),
    ];
    for (resource, reason) in expect {
        assert!(
            has(&rows, resource, reason),
            "missing {resource} / {reason} in {rows:?}"
        );
    }
    assert_eq!(rows.len(), expect.len(), "one row per change: {rows:?}");
    assert!(
        rows.iter().all(|(_, why)| !why.contains("another-horse")),
        "never the password"
    );
}

/// F3: a refused attempt writes nothing but one deny row; N2: so does a `scope_not_held` grant refusal.
#[tokio::test]
async fn an_escalation_refusal_writes_one_deny_row_and_no_detail_row() {
    let w = world().await;
    let ned = add_user(&w.pool, "ned").await;
    grant_role(&w.pool, "user", &ned.to_string(), "admin", "admin:roles").await;
    grant_role(
        &w.pool,
        "user",
        &ned.to_string(),
        "admin",
        "admin:access_grants",
    )
    .await;
    let token = http_login(w.addr, "ned", PW).await;
    let perms = json!({"permissions": [{"verb": "admin", "resource": "admin:*"}]});
    let (s, v) = w
        .call(Method::PUT, "/admin/roles/mine", &token, Some(perms))
        .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (403, Some("escalation_refused")),
        "{v}"
    );
    let grant =
        json!({"delegate": "alice", "target": "root", "scopes": ["usage_read"], "reason": "x"});
    let (s, v) = w
        .call(Method::POST, "/admin/access-grants", &token, Some(grant))
        .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (403, Some("scope_not_held")),
        "{v}"
    );

    assert!(w.rows(ned, "allow").await.is_empty(), "nothing was changed");
    let denied: Vec<(String, String)> = sqlx::query_as(
        "SELECT resource, reason FROM authz_audit WHERE principal = $1 AND verdict = 'deny' AND via = 'admin' ORDER BY id",
    )
    .bind(ned)
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert_eq!(denied.len(), 2, "{denied:?}");
    assert!(
        has(
            &denied,
            "role:mine",
            "escalation refused: action=put missing=admin admin:*"
        ),
        "{denied:?}"
    );
    assert!(
        has(
            &denied,
            "admin:access_grants",
            "action=create_grant scope=usage_read missing=read admin:usage"
        ),
        "{denied:?}"
    );
}

/// F5: a role PUT must dominate the role's CURRENT set too, so a narrow roles admin cannot empty a role that outranks them.
#[tokio::test]
async fn a_role_put_needs_dominance_over_the_old_set_as_well_as_the_new() {
    let w = world().await;
    let ned = add_user(&w.pool, "ned").await;
    grant_role(&w.pool, "user", &ned.to_string(), "admin", "admin:roles").await;
    grant_role(&w.pool, "user", &ned.to_string(), "invoke", "tool:x").await;
    let token = http_login(w.addr, "ned", PW).await;
    let deploy = json!({"permissions": [{"verb": "invoke", "resource": "tool:deploy"}]});
    w.ok(Method::PUT, "/admin/roles/platform-ops", Some(deploy))
        .await;
    let small = json!({"permissions": [{"verb": "invoke", "resource": "tool:x"}]});
    w.ok(Method::PUT, "/admin/roles/small", Some(small)).await;
    let empty = json!({"permissions": []});

    let (s, v) = w
        .call(
            Method::PUT,
            "/admin/roles/platform-ops",
            &token,
            Some(empty.clone()),
        )
        .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (403, Some("escalation_refused")),
        "{v}"
    );
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("invoke tool:deploy"),
        "{v}"
    );
    let (_, role) = w
        .call(Method::GET, "/admin/roles/platform-ops", &w.root, None)
        .await;
    assert_eq!(
        role["permissions"],
        json!([{"verb": "invoke", "resource": "tool:deploy"}]),
        "unchanged"
    );
    let denied: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE principal = $1 AND verdict = 'deny' AND resource = 'role:platform-ops'",
    )
    .bind(ned)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(denied, 1);
    // Twins: a role whose current set the actor dominates can be emptied, and a superuser empties any role.
    let (s, v) = w
        .call(
            Method::PUT,
            "/admin/roles/small",
            &token,
            Some(empty.clone()),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    w.ok(Method::PUT, "/admin/roles/platform-ops", Some(empty))
        .await;
}

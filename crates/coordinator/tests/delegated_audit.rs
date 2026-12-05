//! Delegated access, cycle 4 (docs/specs/2026-12-05-v2-delegated-access.md D6): `GET /v1/delegated/audit`, scope `audit_read`.
//! Rows are written straight into `authz_audit`. alice and carol are targets, bob the delegate, dave has no grant.

mod common;

use common::delegated_http::{self as dh};
use common::{grant_role, http_login, spawn_admin_server_tuned};
use kubeclaw_store::access_grant::{self, Scope};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

const PW: &str = "correct-horse-battery-22";

struct W {
    addr: std::net::SocketAddr,
    pool: PgPool,
    tokens: std::collections::HashMap<&'static str, String>,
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
    let root = add_user(&pool, "root").await;
    grant_role(&pool, "user", &root.to_string(), "admin", "admin:*").await;
    let turns = std::sync::Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default());
    let addr = spawn_admin_server_tuned(pool.clone(), turns, |s| s).await;
    let mut tokens = std::collections::HashMap::new();
    for name in ["alice", "bob", "carol", "dave"] {
        add_user(&pool, name).await;
        tokens.insert(name, http_login(addr, name, PW).await);
    }
    W {
        addr,
        pool,
        tokens,
        _guard: guard,
    }
}

impl W {
    async fn get(&self, who: &str, path: &str) -> (u16, Value) {
        dh::get(self.addr, &self.tokens[who], path).await
    }

    async fn grant(&self, delegate: &str, target: &str, scopes: &[Scope]) -> Uuid {
        dh::grant(&self.pool, delegate, target, scopes, "root").await
    }

    /// One audit row of `who` (None: no principal); returns its id.
    async fn row(
        &self,
        who: Option<&str>,
        resource: &str,
        verdict: &str,
        via: Option<&str>,
    ) -> i64 {
        let principal = match who {
            Some(n) => Some(dh::uid(&self.pool, n).await),
            None => None,
        };
        sqlx::query_scalar(
            "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via, rationale) \
             VALUES ($1, 'invoke', $2, $3, 'why', $4, 'because') RETURNING id",
        )
        .bind(principal)
        .bind(resource)
        .bind(verdict)
        .bind(via)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }
}

fn items(v: &Value) -> Vec<Value> {
    v["items"].as_array().cloned().unwrap_or_default()
}

fn ids(v: &Value) -> Vec<i64> {
    items(v).iter().map(|i| i["id"].as_i64().unwrap()).collect()
}

/// Only the rows this test wrote (the logins and grants write rows of their own).
const URL: &str = "/v1/delegated/audit?resource=t:x";

async fn seed(w: &W) -> (i64, i64, i64) {
    let a = w.row(Some("alice"), "t:x", "allow", None).await;
    let c = w.row(Some("carol"), "t:x", "deny", None).await;
    let a2 = w
        .row(Some("alice"), "t:x", "deny", Some("delegate:abc"))
        .await;
    w.row(Some("bob"), "t:x", "allow", None).await;
    w.row(Some("dave"), "t:x", "allow", None).await;
    w.row(None, "t:x", "deny", None).await;
    w.row(Some("root"), "admin:access_grants", "allow", None)
        .await;
    (a, c, a2)
}

#[tokio::test]
async fn a_grant_shows_the_targets_rows_newest_first_with_user_and_rationale() {
    let w = world().await;
    let (a, c, a2) = seed(&w).await;
    w.grant("bob", "alice", &[Scope::AuditRead]).await;
    let (status, body) = w.get("bob", URL).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(ids(&body), vec![a2, a]);
    let first = &items(&body)[0];
    assert_eq!(first["user"]["username"], "alice");
    assert_eq!(first["user"]["integration"], false);
    assert_eq!(first["rationale"], "because");
    assert_eq!(first["via"], "delegate:abc");
    for k in [
        "resource",
        "verb",
        "verdict",
        "reason",
        "turn_id",
        "agent_run_id",
        "created_at",
    ] {
        assert!(first.get(k).is_some(), "{k}");
    }
    // All targets, then one by name; a second target joins the all-set.
    w.grant("bob", "carol", &[Scope::AuditRead]).await;
    assert_eq!(ids(&w.get("bob", URL).await.1), vec![a2, c, a]);
    assert_eq!(
        ids(&w.get("bob", &format!("{URL}&user=carol")).await.1),
        vec![c]
    );
    assert_eq!(
        ids(&w.get("bob", &format!("{URL}&verdict=allow")).await.1),
        vec![a]
    );
}

#[tokio::test]
async fn paging_across_two_pages_and_an_unfiltered_read_never_leaks_other_principals() {
    let w = world().await;
    let (a, _, a2) = seed(&w).await;
    w.grant("bob", "alice", &[Scope::AuditRead]).await;
    let (_, p1) = w.get("bob", &format!("{URL}&limit=1")).await;
    assert_eq!(ids(&p1), vec![a2]);
    let cursor = p1["next_cursor"].as_str().expect("a next page").to_string();
    let (_, p2) = w
        .get("bob", &format!("{URL}&limit=1&cursor={cursor}"))
        .await;
    assert_eq!(ids(&p2), vec![a]);
    assert!(p2["next_cursor"].is_null());
    // Without the resource filter: only alice's rows, whatever their kind (her login rows included).
    let (_, all) = w.get("bob", "/v1/delegated/audit?limit=100").await;
    assert!(!items(&all).is_empty());
    assert!(items(&all).iter().all(|i| i["user"]["username"] == "alice"));
}

#[tokio::test]
async fn no_grant_wrong_scope_other_target_expired_revoked_and_integration_read_nothing() {
    let w = world().await;
    let (a, _, a2) = seed(&w).await;
    let empty = |b: &Value| items(b).is_empty();
    // dave: no grant at all.
    let (s, b) = w.get("dave", URL).await;
    assert!((s, empty(&b)) == (200, true), "{s} {b}");
    assert_eq!(w.get("dave", &format!("{URL}&user=alice")).await.0, 404);
    // bob: wrong scope; grant on another target.
    w.grant("bob", "carol", &[Scope::UsageRead]).await;
    assert!(empty(&w.get("bob", URL).await.1));
    assert_eq!(w.get("bob", &format!("{URL}&user=carol")).await.0, 404);
    let g = w.grant("dave", "carol", &[Scope::AuditRead]).await;
    assert_eq!(w.get("dave", &format!("{URL}&user=alice")).await.0, 404);
    assert_eq!(w.get("dave", &format!("{URL}&user=nobody")).await.0, 404);
    dh::revoke(&w.pool, g, "root").await;
    // expired and revoked grants on alice
    let g = w.grant("bob", "alice", &[Scope::AuditRead]).await;
    assert_eq!(ids(&w.get("bob", URL).await.1), vec![a2, a]);
    dh::expire(&w.pool, g).await;
    assert!(empty(&w.get("bob", URL).await.1), "expired");
    assert_eq!(w.get("bob", &format!("{URL}&user=alice")).await.0, 404);
    let g = w.grant("bob", "alice", &[Scope::AuditRead]).await;
    dh::revoke(&w.pool, g, "root").await;
    assert!(empty(&w.get("bob", URL).await.1), "revoked");
    w.grant("bob", "alice", &[Scope::AuditRead]).await;
    assert_eq!(ids(&w.get("bob", URL).await.1), vec![a2, a]);
    assert!(
        access_grant::set_integration(&w.pool, dh::uid(&w.pool, "bob").await, true)
            .await
            .unwrap()
    );
    assert!(empty(&w.get("bob", URL).await.1), "integration delegate");
}

#[tokio::test]
async fn an_api_key_is_session_required_and_bad_parameters_are_400() {
    let w = world().await;
    w.grant("bob", "alice", &[Scope::AuditRead]).await;
    let key = dh::api_key(w.addr, &w.tokens["bob"], "bob").await;
    let (status, body) = dh::get(w.addr, &key, URL).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (403, Some("session_required"))
    );
    assert_eq!(w.get("bob", URL).await.0, 200, "twin: the session");
    // Every parameter error has its own code and names the parameter; none is the generic `bad_request`.
    for (q, code, field) in [
        ("verdict=maybe", "invalid_verdict", "verdict"),
        ("since=yesterday", "invalid_since", "since"),
        ("until=2026-13-45", "invalid_until", "until"),
        ("cursor=x", "invalid_cursor", "cursor"),
        ("limit=0", "invalid_limit", "limit"),
        ("limit=501", "invalid_limit", "limit"),
        ("limit=many", "invalid_limit", "limit"),
        ("state=allow", "unknown_parameter", "state"),
    ] {
        let (status, v) = w.get("bob", &format!("{URL}&{q}")).await;
        assert_eq!(
            (status, v["code"].as_str(), v["field"].as_str()),
            (400, Some(code), Some(field)),
            "{q}: {v}"
        );
        assert!(v["message"].as_str().is_some_and(|m| !m.is_empty()), "{q}");
    }
    for ok in ["verdict=deny", "since=2026-01-01T00:00:00Z", "limit=500"] {
        assert_eq!(w.get("bob", &format!("{URL}&{ok}")).await.0, 200, "{ok}");
    }
}

#[tokio::test]
async fn created_at_is_the_one_timestamp_format_and_the_user_is_the_one_reference() {
    let w = world().await;
    seed(&w).await;
    w.grant("bob", "alice", &[Scope::AuditRead]).await;
    let (_, body) = w.get("bob", URL).await;
    for item in items(&body) {
        let t = item["created_at"].as_str().unwrap();
        assert!(
            t.len() == 24 && t.ends_with('Z') && &t[19..20] == ".",
            "{t}"
        );
        let mut keys: Vec<&str> = item["user"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["id", "integration", "username"]);
    }
}

#[tokio::test]
async fn since_is_inclusive_and_until_exclusive() {
    let w = world().await;
    let (a, _, a2) = seed(&w).await;
    w.grant("bob", "alice", &[Scope::AuditRead]).await;
    sqlx::query("UPDATE authz_audit SET created_at = '2026-01-01T00:00:00Z' WHERE id = $1")
        .bind(a)
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE authz_audit SET created_at = '2026-01-02T00:00:00Z' WHERE id = $1")
        .bind(a2)
        .execute(&w.pool)
        .await
        .unwrap();
    let since = |t: &str| format!("{URL}&since={t}");
    assert_eq!(
        ids(&w.get("bob", &since("2026-01-02T00:00:00Z")).await.1),
        vec![a2]
    );
    assert_eq!(
        ids(&w.get("bob", &since("2026-01-01T00:00:00Z")).await.1),
        vec![a2, a]
    );
    let until = |t: &str| format!("{URL}&until={t}");
    assert_eq!(
        ids(&w.get("bob", &until("2026-01-02T00:00:00Z")).await.1),
        vec![a]
    );
    assert!(ids(&w.get("bob", &until("2026-01-01T00:00:00Z")).await.1).is_empty());
    let both = format!("{URL}&since=2026-01-01T00:00:00Z&until=2026-01-02T00:00:00Z");
    assert_eq!(ids(&w.get("bob", &both).await.1), vec![a]);
}

#[tokio::test]
async fn an_integration_target_is_labelled_and_an_erased_target_is_gone() {
    let w = world().await;
    let (a, c, _) = seed(&w).await;
    w.grant("bob", "alice", &[Scope::AuditRead]).await;
    w.grant("bob", "carol", &[Scope::AuditRead]).await;
    let carol = dh::uid(&w.pool, "carol").await;
    assert!(access_grant::set_integration(&w.pool, carol, true)
        .await
        .unwrap());
    let (s, body) = w.get("bob", &format!("{URL}&user=carol")).await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(ids(&body), vec![c]);
    assert_eq!(items(&body)[0]["user"]["integration"], true);
    // Erased: not readable by name, absent from the all-targets read.
    sqlx::query(r#"UPDATE "user" SET erased_at = now() WHERE username = 'carol'"#)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(w.get("bob", &format!("{URL}&user=carol")).await.0, 404);
    let (_, all) = w.get("bob", URL).await;
    assert_eq!(ids(&all).len(), 2);
    assert!(!ids(&all).contains(&c) && ids(&all).contains(&a));
}

#[tokio::test]
async fn an_operator_row_that_names_the_target_is_not_returned() {
    let w = world().await;
    w.grant("bob", "alice", &[Scope::AuditRead]).await;
    // The shape of a grant-creation detail row: principal = the operator, the reason names the target.
    let root = dh::uid(&w.pool, "root").await;
    let named: i64 = sqlx::query_scalar(
        "INSERT INTO authz_audit (principal, verb, resource, verdict, reason) \
         VALUES ($1, 'admin', 'admin:access_grants', 'allow', 'grant created: delegate bob, target alice, scopes audit_read') RETURNING id",
    )
    .bind(root)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    let (s, all) = w.get("bob", "/v1/delegated/audit?limit=200").await;
    assert_eq!(s, 200, "{all}");
    assert!(!ids(&all).contains(&named), "{all}");
    assert!(items(&all).iter().all(|i| i["user"]["username"] == "alice"));
    // Not even when asked for by its resource.
    let (_, by_res) = w
        .get("bob", "/v1/delegated/audit?resource=admin:access_grants")
        .await;
    assert!(ids(&by_res).is_empty(), "{by_res}");
}

//! `GET /v1/notice-grants`, `DELETE /v1/notice-grants/:capability` and `DELETE /v1/notice-grants`: the real admin router and
//! policy engine over a real Postgres, driven over HTTP.
mod common;

use common::approvals_world::{seed_password, PASSWORD};
use common::{http_login, insert_user, spawn_admin_server};
use kubeclaw_store::notice_grant;
use reqwest::Method;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::net::SocketAddr;
use uuid::Uuid;

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    addr: SocketAddr,
    http: reqwest::Client,
    alice: Uuid,
    bob: Uuid,
    alice_token: String,
}

struct Answer {
    status: u16,
    allow: Option<String>,
    body: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
    fn code(&self) -> Option<String> {
        self.json()["code"].as_str().map(str::to_string)
    }
}

async fn world() -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    let bob = insert_user(&pool, "bob").await;
    seed_password(&pool, alice).await;
    seed_password(&pool, bob).await;
    let addr = spawn_admin_server(pool.clone()).await;
    let alice_token = http_login(addr, "alice", PASSWORD).await;
    W {
        pool,
        _g: g,
        addr,
        http: reqwest::Client::new(),
        alice: alice.0,
        bob: bob.0,
        alice_token,
    }
}

impl W {
    async fn call(&self, method: Method, path: &str, token: Option<&str>) -> Answer {
        let mut req = self
            .http
            .request(method, format!("http://{}{}", self.addr, path));
        if let Some(t) = token {
            req = req.bearer_auth(t);
        }
        let r = req.send().await.unwrap();
        let status = r.status().as_u16();
        let allow = r
            .headers()
            .get("allow")
            .map(|v| v.to_str().unwrap().to_string());
        Answer {
            status,
            allow,
            body: r.text().await.unwrap(),
        }
    }

    async fn get(&self, path: &str, token: &str) -> Answer {
        self.call(Method::GET, path, Some(token)).await
    }

    async fn delete(&self, path: &str, token: &str) -> Answer {
        self.call(Method::DELETE, path, Some(token)).await
    }

    async fn grant(&self, user: Uuid, cap: &str) {
        notice_grant::grant(&self.pool, user, cap, "chan", &format!("conv-{cap}"))
            .await
            .unwrap();
    }

    /// Makes the user's row for `cap` an expired one.
    async fn expire(&self, user: Uuid, cap: &str) {
        sqlx::query(
            "UPDATE notice_grant SET created_at = now() - interval '100 days', \
             expires_at = now() - interval '1 day' WHERE principal = $1 AND capability = $2",
        )
        .bind(user)
        .bind(cap)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn rows(&self, user: Uuid) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT capability FROM notice_grant WHERE principal = $1 ORDER BY capability",
        )
        .bind(user)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    async fn audit(&self, user: Uuid) -> Vec<(String, String, String, String, Option<String>)> {
        sqlx::query_as(
            "SELECT resource, verb, verdict, reason, via FROM authz_audit \
             WHERE principal = $1 AND resource LIKE 'notice-grant:%' ORDER BY id",
        )
        .bind(user)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    /// An API key of alice's, minted through her session.
    async fn key(&self, extra: Value) -> String {
        let mut body = json!({"name": Uuid::new_v4().to_string()});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let r = self
            .http
            .post(format!("http://{}/v1/api-keys", self.addr))
            .bearer_auth(&self.alice_token)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 201);
        let v: Value = r.json().await.unwrap();
        v["key"].as_str().unwrap().to_string()
    }
}

fn stamp_shape(s: &str) -> bool {
    let b = s.as_bytes();
    s.len() == 24
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && b[13] == b':'
        && b[16] == b':'
        && b[19] == b'.'
        && b[23] == b'Z'
        && s.chars()
            .enumerate()
            .all(|(i, c)| [4, 7, 10, 13, 16, 19, 23].contains(&i) || c.is_ascii_digit())
}

/// A `DELETE` with the request line exactly as given (no URL normalisation), answered as raw text.
async fn raw_delete(addr: SocketAddr, target: &str, token: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "DELETE {target} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    out
}

#[tokio::test]
async fn list_is_the_callers_active_grants_in_name_order() {
    let w = world().await;
    let empty = w.get("/v1/notice-grants", &w.alice_token).await;
    assert_eq!(empty.status, 200);
    assert_eq!(empty.json(), json!({"items": [], "next_cursor": null}));

    for cap in ["scanner", "backup", "mailer", "old"] {
        w.grant(w.alice, cap).await;
    }
    w.expire(w.alice, "old").await;
    let a = w.get("/v1/notice-grants", &w.alice_token).await;
    assert_eq!(a.status, 200);
    let v = a.json();
    let items = v["items"].as_array().unwrap();
    let names: Vec<&str> = items
        .iter()
        .map(|i| i["capability"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["backup", "mailer", "scanner"]);
    assert!(v["next_cursor"].is_null());
    for item in items {
        let mut keys: Vec<&str> = item
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "capability",
                "channel_instance",
                "conversation_ref",
                "created_at",
                "expires_at"
            ]
        );
        assert_eq!(item["channel_instance"], "chan");
        assert!(stamp_shape(item["created_at"].as_str().unwrap()), "{item}");
        assert!(stamp_shape(item["expires_at"].as_str().unwrap()), "{item}");
    }
    assert_eq!(items[0]["conversation_ref"], "conv-backup");
}

#[tokio::test]
async fn list_pages_with_limit_and_cursor() {
    let w = world().await;
    for cap in ["cc", "aa", "bb"] {
        w.grant(w.alice, cap).await;
    }
    let mut seen = Vec::new();
    let mut path = "/v1/notice-grants?limit=1".to_string();
    let mut pages = 0;
    loop {
        let a = w.get(&path, &w.alice_token).await;
        assert_eq!(a.status, 200, "{}", a.body);
        let v = a.json();
        assert_eq!(v["items"].as_array().unwrap().len(), 1);
        seen.push(v["items"][0]["capability"].as_str().unwrap().to_string());
        pages += 1;
        match v["next_cursor"].as_str() {
            Some(c) => path = format!("/v1/notice-grants?limit=1&cursor={c}"),
            None => break,
        }
    }
    assert_eq!(
        (seen, pages),
        (vec!["aa".into(), "bb".into(), "cc".into()], 3)
    );
    let bad = w
        .get("/v1/notice-grants?cursor=not-a-cursor", &w.alice_token)
        .await;
    assert_eq!(
        (bad.status, bad.code().as_deref()),
        (400, Some("invalid_cursor"))
    );
}

#[tokio::test]
async fn owner_isolation() {
    let w = world().await;
    w.grant(w.alice, "shared").await;
    w.grant(w.alice, "mine").await;
    w.grant(w.bob, "shared").await;
    w.grant(w.bob, "bobs").await;
    let a = w.get("/v1/notice-grants", &w.alice_token).await.json();
    let names: Vec<&str> = a["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["capability"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["mine", "shared"]);

    let before = w.audit(w.bob).await.len();
    let d = w.delete("/v1/notice-grants/bobs", &w.alice_token).await;
    assert_eq!((d.status, d.body.as_str()), (204, ""));
    assert_eq!(w.rows(w.bob).await, ["bobs", "shared"]);
    assert_eq!(
        w.audit(w.bob).await.len(),
        before,
        "bob's audit is unchanged"
    );
    assert_eq!(w.rows(w.alice).await, ["mine", "shared"]);

    let d = w.delete("/v1/notice-grants", &w.alice_token).await;
    assert_eq!(d.status, 204);
    assert!(w.rows(w.alice).await.is_empty());
    assert_eq!(w.rows(w.bob).await, ["bobs", "shared"], "bob's rows stay");
}

#[tokio::test]
async fn delete_one_is_204_with_and_without_a_row_and_for_an_expired_row() {
    let w = world().await;
    w.grant(w.alice, "scanner").await;
    w.grant(w.alice, "old").await;
    w.expire(w.alice, "old").await;
    for cap in ["scanner", "scanner", "neverhad", "old"] {
        let d = w
            .delete(&format!("/v1/notice-grants/{cap}"), &w.alice_token)
            .await;
        assert_eq!((d.status, d.body.as_str()), (204, ""), "{cap}");
    }
    assert!(
        w.rows(w.alice).await.is_empty(),
        "an expired row is removed too"
    );
}

#[tokio::test]
async fn delete_all_is_204_with_and_without_rows() {
    let w = world().await;
    let d = w.delete("/v1/notice-grants", &w.alice_token).await;
    assert_eq!((d.status, d.body.as_str()), (204, ""));
    w.grant(w.alice, "a1").await;
    w.grant(w.alice, "b1").await;
    w.grant(w.alice, "c1").await;
    w.expire(w.alice, "c1").await;
    let d = w.delete("/v1/notice-grants", &w.alice_token).await;
    assert_eq!((d.status, d.body.as_str()), (204, ""));
    assert!(w.rows(w.alice).await.is_empty());
}

#[tokio::test]
async fn delete_validates_the_name() {
    let w = world().await;
    w.grant(w.alice, "scanner").await;
    w.grant(w.alice, "all_but").await;
    let long62 = "a".repeat(62);
    for seg in [
        "all",
        "ALL",
        "__x",
        long62.as_str(),
        "%61ll",
        "a%252fb",
        "a%2fb",
        "%ff",
    ] {
        let d = w
            .delete(&format!("/v1/notice-grants/{seg}"), &w.alice_token)
            .await;
        let v = d.json();
        assert_eq!(
            (d.status, v["code"].as_str(), v["field"].as_str()),
            (400, Some("invalid_capability"), Some("capability")),
            "{seg}: {}",
            d.body
        );
        assert_eq!(v["message"], "`capability` is not a capability name");
        assert_eq!(w.rows(w.alice).await, ["all_but", "scanner"], "{seg}");
    }
    // An encoded dot segment: a client would fold it away, so it is sent raw.
    let raw = raw_delete(w.addr, "/v1/notice-grants/%2e%2e", &w.alice_token).await;
    assert!(raw.starts_with("HTTP/1.1 400"), "{raw}");
    assert!(raw.contains("\"invalid_capability\""), "{raw}");
    assert_eq!(w.rows(w.alice).await, ["all_but", "scanner"]);
    let d = w.delete("/v1/notice-grants/Scanner", &w.alice_token).await;
    assert_eq!(d.status, 204);
    assert_eq!(w.rows(w.alice).await, ["all_but"]);
    let d = w
        .delete("/v1/notice-grants/%41LL_BUT", &w.alice_token)
        .await;
    assert_eq!(d.status, 204);
    assert!(
        w.rows(w.alice).await.is_empty(),
        "a percent-encoded capital folds"
    );
}

#[tokio::test]
async fn credentials() {
    let w = world().await;
    let approvals_key = w.key(json!({"approvals": true})).await;
    let plain_key = w.key(json!({"approvals": false})).await;
    let tool_key = w.key(json!({"tools": ["plain"]})).await;
    let anon = kubeclaw_store::ANONYMOUS_PRINCIPAL;
    let name: String = sqlx::query_scalar(r#"SELECT username FROM "user" WHERE id = $1"#)
        .bind(anon)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(anon)
        .execute(&w.pool)
        .await
        .unwrap();
    seed_password(&w.pool, kubeclaw_store::PrincipalId(anon)).await;
    let anon_token = http_login(w.addr, &name, PASSWORD).await;
    let carol = insert_user(&w.pool, "carol").await;
    seed_password(&w.pool, carol).await;
    let expired_token = http_login(w.addr, "carol", PASSWORD).await;
    sqlx::query(
        "UPDATE admin_session SET expires_at = now() - interval '1 hour' WHERE principal = $1",
    )
    .bind(carol.0)
    .execute(&w.pool)
    .await
    .unwrap();
    let dave = insert_user(&w.pool, "dave").await;
    seed_password(&w.pool, dave).await;
    let disabled_token = http_login(w.addr, "dave", PASSWORD).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(dave.0)
        .execute(&w.pool)
        .await
        .unwrap();

    let routes = [
        (Method::GET, "/v1/notice-grants"),
        (Method::DELETE, "/v1/notice-grants"),
        (Method::DELETE, "/v1/notice-grants/scanner"),
    ];
    for (m, path) in routes {
        let who = format!("{m} {path}");
        // No credential: 401 even with a bad query (and a bad path on the single delete).
        let bad_path = path.replace("scanner", "ALL");
        for p in [path.to_string(), format!("{bad_path}?x=1")] {
            let a = w.call(m.clone(), &p, None).await;
            assert_eq!((a.status, a.code().is_some()), (401, true), "{who} {p}");
        }
        for (label, token, want) in [
            ("session", &w.alice_token, (None, true)),
            ("approvals key", &approvals_key, (None, true)),
            (
                "plain key",
                &plain_key,
                (Some("approvals_key_required"), false),
            ),
            ("tool key", &tool_key, (Some("key_scope"), false)),
            ("anonymous", &anon_token, (Some("unauthorized"), false)),
            ("expired", &expired_token, (Some("unauthorized"), false)),
            ("disabled", &disabled_token, (Some("unauthorized"), false)),
        ] {
            let a = w.call(m.clone(), path, Some(token)).await;
            match want.0 {
                None => assert!(matches!(a.status, 200 | 204), "{who} {label}: {}", a.body),
                Some(code) => {
                    let status = if code == "unauthorized" { 401 } else { 403 };
                    assert_eq!(a.status, status, "{who} {label}: {}", a.body);
                    if status == 403 {
                        assert_eq!(a.code().as_deref(), Some(code), "{who} {label}");
                    }
                }
            }
        }
    }
    // A plain key sees 403 before any path error.
    let a = w.delete("/v1/notice-grants/%ff", &plain_key).await;
    assert_eq!(
        (a.status, a.code().as_deref()),
        (403, Some("approvals_key_required"))
    );
    let a = w.delete("/v1/notice-grants/ALL", &plain_key).await;
    assert_eq!(
        (a.status, a.code().as_deref()),
        (403, Some("approvals_key_required"))
    );
    assert_eq!(
        a.json()["message"],
        "this API key cannot use the notice grants API; create one with \"approvals\": true"
    );
    // The anonymous principal is a 401 with the standard body.
    let a = w.get("/v1/notice-grants", &anon_token).await;
    assert_eq!((a.status, a.code().is_some()), (401, true));
}

#[tokio::test]
async fn unknown_parameter_and_other_methods() {
    let w = world().await;
    w.grant(w.alice, "scanner").await;
    for (m, path) in [
        (Method::GET, "/v1/notice-grants?x=1"),
        (Method::DELETE, "/v1/notice-grants?x=1"),
        (Method::DELETE, "/v1/notice-grants/scanner?x=1"),
    ] {
        let a = w.call(m.clone(), path, Some(&w.alice_token)).await;
        assert_eq!(
            (a.status, a.code().as_deref()),
            (400, Some("unknown_parameter")),
            "{m} {path}"
        );
    }
    assert_eq!(w.rows(w.alice).await, ["scanner"], "nothing was deleted");
    let list_allow = |a: &Answer| {
        let mut parts: Vec<String> = a
            .allow
            .as_deref()
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| s != "HEAD")
            .collect();
        parts.sort();
        parts
    };
    for m in [Method::POST, Method::PUT, Method::PATCH] {
        let a = w
            .call(m.clone(), "/v1/notice-grants", Some(&w.alice_token))
            .await;
        assert_eq!((a.status, a.code().is_some()), (405, true), "{m}");
        assert_eq!(list_allow(&a), ["DELETE", "GET"], "{m}");
        let a = w
            .call(m.clone(), "/v1/notice-grants/scanner", Some(&w.alice_token))
            .await;
        assert_eq!(a.status, 405, "{m}");
        assert_eq!(list_allow(&a), ["DELETE"], "{m}");
    }
    assert_eq!(
        w.rows(w.alice).await,
        ["scanner"],
        "no row was created or changed"
    );
}

#[tokio::test]
async fn audit_rows_have_via_api() {
    let w = world().await;
    for cap in ["aa", "bb", "cc", "dd"] {
        w.grant(w.alice, cap).await;
    }
    w.expire(w.alice, "dd").await;
    let granted = w.audit(w.alice).await.len();
    assert_eq!(granted, 4);
    w.delete("/v1/notice-grants/aa", &w.alice_token).await;
    w.delete("/v1/notice-grants/aa", &w.alice_token).await;
    w.delete("/v1/notice-grants/missing", &w.alice_token).await;
    w.delete("/v1/notice-grants/dd", &w.alice_token).await;
    let rows = w.audit(w.alice).await;
    assert_eq!(
        rows.len(),
        granted + 1,
        "one row for the one active row removed"
    );
    assert_eq!(
        rows.last().unwrap(),
        &(
            "notice-grant:aa".to_string(),
            "invoke".to_string(),
            "allow".to_string(),
            "notice_revoked".to_string(),
            Some("api".to_string())
        )
    );
    w.delete("/v1/notice-grants", &w.alice_token).await;
    w.delete("/v1/notice-grants", &w.alice_token).await;
    let revoked: Vec<_> = w
        .audit(w.alice)
        .await
        .into_iter()
        .filter(|r| r.3 == "notice_revoked")
        .collect();
    let names: Vec<&str> = revoked.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(
        names,
        ["notice-grant:aa", "notice-grant:bb", "notice-grant:cc"]
    );
    assert!(revoked.iter().all(|r| r.4.as_deref() == Some("api")));
}

#[tokio::test]
async fn error_bodies_are_the_standard_envelope() {
    let w = world().await;
    let plain = w.key(json!({"approvals": false})).await;
    let cases = [
        (
            w.call(Method::GET, "/v1/notice-grants", None).await,
            401,
            None,
        ),
        (w.get("/v1/notice-grants", &plain).await, 403, None),
        (
            w.call(Method::POST, "/v1/notice-grants", Some(&w.alice_token))
                .await,
            405,
            None,
        ),
        (
            w.delete("/v1/notice-grants/ALL", &w.alice_token).await,
            400,
            Some("capability"),
        ),
    ];
    for (a, status, field) in cases {
        assert_eq!(a.status, status, "{}", a.body);
        let v = a.json();
        assert!(
            v["code"].is_string() && v["message"].is_string(),
            "{}",
            a.body
        );
        assert_eq!(v["field"].as_str(), field, "{}", a.body);
    }
}

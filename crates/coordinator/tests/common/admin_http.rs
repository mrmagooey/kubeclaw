//! A real admin server on Postgres with one admin holding chosen grants, plus request helpers for the capability-registry
//! admin tests. Built on `common::spawn_admin_server_with` and `common::http_login`.
use super::{grant_role, http_login, spawn_admin_server_with};
use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::Argon2;
use kubeclaw_broker::{Catalog, KeyRing};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

pub const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

pub struct Admin {
    pub addr: std::net::SocketAddr,
    pub client: reqwest::Client,
    pub token: String,
    pub pool: PgPool,
    pub _g: kubeclaw_test_support::Guard,
}

/// An admin with `admin` on `admin:capabilities` (so read and write).
pub async fn admin() -> Admin {
    admin_with(&[("admin", "admin:capabilities")]).await
}

pub async fn admin_with(grants: &[(&str, &str)]) -> Admin {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(b"admin password 123", &salt)
        .unwrap()
        .to_string();
    let id: Uuid = sqlx::query_scalar(r#"INSERT INTO "user" (username, status, password_hash) VALUES ('admin', 'active', $1) RETURNING id"#)
        .bind(&hash)
        .fetch_one(&pool)
        .await
        .unwrap();
    for (verb, resource) in grants {
        grant_role(&pool, "user", &id.to_string(), verb, resource).await;
    }
    let addr =
        spawn_admin_server_with(pool.clone(), Catalog::default(), KeyRing::generate("k1")).await;
    let token = http_login(addr, "admin", "admin password 123").await;
    Admin {
        addr,
        client: reqwest::Client::new(),
        token,
        pool,
        _g: g,
    }
}

pub fn manifest(name: &str, tools: Option<Value>) -> Value {
    let mut m = json!({
        "name": name, "image": format!("ghcr.io/kubeclaw/{name}@sha256:{DIGEST}"),
        "endpoint": format!("http://{name}.test:8080/mcp"), "credentials": [], "hooks": []
    });
    if let Some(t) = tools {
        m["tools"] = t;
    }
    m
}

pub async fn put(a: &Admin, name: &str, body: &Value) -> (u16, Value) {
    let r = a
        .client
        .put(format!(
            "http://{}/admin/registry/capabilities/{name}",
            a.addr
        ))
        .bearer_auth(&a.token)
        .json(body)
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

pub async fn get_json(a: &Admin, path: &str) -> (u16, Value) {
    let r = a
        .client
        .get(format!("http://{}{path}", a.addr))
        .bearer_auth(&a.token)
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

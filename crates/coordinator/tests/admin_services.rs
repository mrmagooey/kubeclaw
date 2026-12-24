//! `/admin/services` (spec 5.5): operator services (shared and per-user templates), name rules, transitions, delete.

mod common;

use std::sync::Arc;

use common::{http_login, seed_service, spawn_admin_server_full, SeedService};
use kubeclaw_broker::{Catalog, CatalogEntry, CredentialPosition, Destination, SecretRef};
use kubeclaw_coordinator::secrets::writer::{FakeSecretWriter, SecretWriteError};
use kubeclaw_coordinator::secrets::{BackendKind, SecretsConfig};
use kubeclaw_test_support::fixtures::{grant_role_verb, insert_local_user};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const PW: &str = "correct-horse-battery-1";

struct World {
    addr: std::net::SocketAddr,
    token: String,
    writer: Arc<FakeSecretWriter>,
    pool: PgPool,
    http: reqwest::Client,
    _g: kubeclaw_test_support::Guard,
}

fn catalog_with(id: &str) -> Catalog {
    Catalog {
        entries: vec![CatalogEntry {
            requests: None,
            websocket: false,
            id: id.to_string(),
            destination: Destination::Host {
                host: "api.brave.test".into(),
                port: 443,
            },
            scheme: Default::default(),
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: Some(SecretRef {
                kind: "Secret".into(),
                name: "broker-credentials".into(),
                key: "brave".into(),
            }),
        }],
    }
}

async fn world() -> World {
    world_on(BackendKind::Kubernetes).await
}

async fn world_on(backend: BackendKind) -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let admin = insert_local_user(&pool, "root", PW).await;
    for grant in ["admin:services", "admin:secrets"] {
        grant_role_verb(&pool, "user", &admin.to_string(), "admin", grant).await;
    }
    let writer = Arc::new(FakeSecretWriter::new());
    let addr = spawn_admin_server_full(
        pool.clone(),
        writer.clone(),
        SecretsConfig {
            backend,
            ..SecretsConfig::default()
        },
        catalog_with("brave"),
    )
    .await;
    let token = http_login(addr, "root", PW).await;
    World {
        addr,
        token,
        writer,
        pool,
        http: reqwest::Client::new(),
        _g: g,
    }
}

impl World {
    fn url(&self, p: &str) -> String {
        format!("http://{}{p}", self.addr)
    }
    async fn secret(&self, name: &str) {
        let r = self
            .http
            .put(self.url(&format!("/admin/secrets/{name}")))
            .bearer_auth(&self.token)
            .json(&json!({ "value": "v" }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 201);
    }
    async fn add(&self, body: Value) -> reqwest::Response {
        self.http
            .post(self.url("/admin/services"))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .unwrap()
    }
    async fn post(&self, path: &str) -> reqwest::Response {
        self.http
            .post(self.url(path))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap()
    }
    async fn list(&self, query: &str) -> Value {
        self.http
            .get(self.url(&format!("/admin/services{query}")))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()["items"]
            .clone()
    }
    async fn status_of(&self, id: &str) -> Option<String> {
        sqlx::query_scalar("SELECT status FROM service WHERE id = $1::uuid")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .unwrap()
    }
}

fn shared_body(name: &str, secret: &str) -> Value {
    json!({ "name": name, "url": "https://api.acme.test/v1", "auth": "bearer", "secret": secret })
}

#[tokio::test]
async fn a_shared_service_is_created_active_and_listed() {
    let w = world().await;
    w.secret("acme-key").await;
    let r = w.add(shared_body("acme", "acme-key")).await;
    assert_eq!(r.status(), 201);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["name"], "acme");
    assert_eq!(v["scope"], "shared");
    assert_eq!(v["status"], "active");
    assert_eq!(v["host"], "api.acme.test");
    assert_eq!(v["port"], 443);
    assert_eq!(v["path_prefix"], "/v1");
    assert_eq!(v["url"], "https://api.acme.test/v1");
    assert_eq!(v["position"], json!({ "type": "bearer" }));
    assert_eq!(v["shared_secret"], "acme-key");
    assert!(v["username"].is_null());
    let listed = w.list("").await;
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["id"], v["id"]);
}

#[tokio::test]
async fn a_per_user_template_is_created_with_no_secret() {
    let w = world().await;
    let r = w
        .add(json!({ "name": "crm", "url": "https://crm.acme.test:8443", "auth": "header:X-Api-Key", "per_user": true }))
        .await;
    assert_eq!(r.status(), 201);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["scope"], "per_user");
    assert!(v["shared_secret"].is_null());
    assert_eq!(v["port"], 8443);
    assert_eq!(
        v["position"],
        json!({ "type": "header", "name": "X-Api-Key" })
    );
    assert_eq!(v["keys"], 0);
}

#[tokio::test]
async fn exactly_one_of_secret_or_per_user_and_the_secret_must_exist() {
    let w = world().await;
    let neither = json!({ "name": "a", "url": "https://a.acme.test", "auth": "bearer" });
    assert_eq!(w.add(neither).await.status(), 400);
    let both = json!({ "name": "a", "url": "https://a.acme.test", "auth": "bearer", "secret": "s", "per_user": true });
    assert_eq!(w.add(both).await.status(), 400);
    let r = w.add(shared_body("a", "no-such-secret")).await;
    assert_eq!(r.status(), 400);
    assert_eq!(
        common::admin_error_message(r).await,
        "unknown shared secret"
    );
    assert!(w.list("").await.as_array().unwrap().is_empty());
}

#[tokio::test]
async fn bad_urls_auth_and_names_are_refused_with_400() {
    let w = world().await;
    w.secret("k").await;
    for (name, url, auth) in [
        ("a", "http://a.acme.test", "bearer"),
        ("a", "https://10.0.0.1", "bearer"),
        ("a", "https://a.acme.test?x=1", "bearer"),
        ("a", "https://a.acme.test", "header:Host"),
        ("a", "https://a.acme.test", "nonsense"),
        ("Bad_Name", "https://a.acme.test", "bearer"),
    ] {
        let r = w.add(shared_body_with(name, url, auth)).await;
        assert_eq!(r.status(), 400, "{name} {url} {auth}");
    }
    assert!(w.list("").await.as_array().unwrap().is_empty());
}

#[tokio::test]
async fn hosts_must_be_dns_names_with_two_labels_and_a_shared_secret_must_be_a_legal_key() {
    let w = world().await;
    w.secret("k").await;
    for url in [
        "https://broker",
        "https://localhost:8443",
        "https://api.acme.test.",
        "https://a.b.123",
        "https://[::1]",
    ] {
        let r = w.add(shared_body_with("a", url, "bearer")).await;
        assert_eq!(r.status(), 400, "{url}");
    }
    // A template host is subject to the same shape rule (the boundary policy is the only thing it skips).
    let r = w
        .add(json!({ "name": "t", "url": "https://10.1.2.3", "auth": "bearer", "per_user": true }))
        .await;
    assert_eq!(r.status(), 400);
    for key in ["bad key", "../x", "a..b", ""] {
        let r = w.add(json!({ "name": "a", "url": "https://a.acme.test", "auth": "bearer", "secret": key })).await;
        assert_eq!(r.status(), 400, "{key:?}");
        assert_eq!(
            common::admin_error_message(r).await,
            "unknown shared secret"
        );
    }
}

#[tokio::test]
async fn service_create_waits_for_the_secrets_row_lock_and_fails_if_the_secret_vanishes() {
    let w = world().await;
    w.secret("k").await;
    // The secret exists at the pre-check but is gone by the time the insert runs: simulate by deleting the row in a lock-holding tx.
    let mut tx = w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM secret_meta WHERE owner_user_id IS NULL AND key = 'k' FOR UPDATE")
        .fetch_optional(&mut *tx)
        .await
        .unwrap();
    let body = shared_body("acme", "k");
    let (http, url, token) = (w.http.clone(), w.url("/admin/services"), w.token.clone());
    let create = tokio::spawn(async move {
        http.post(url)
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .unwrap()
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        !create.is_finished(),
        "service create must wait on the secret's row lock"
    );
    sqlx::query("DELETE FROM secret_meta WHERE owner_user_id IS NULL AND key = 'k'")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let r = create.await.unwrap();
    assert_eq!(r.status(), 400);
    assert!(
        w.list("").await.as_array().unwrap().is_empty(),
        "no service points at the deleted secret"
    );
}

fn shared_body_with(name: &str, url: &str, auth: &str) -> Value {
    json!({ "name": name, "url": url, "auth": auth, "secret": "k" })
}

#[tokio::test]
async fn names_may_not_collide_with_catalog_ids_or_other_services() {
    let w = world().await;
    w.secret("k").await;
    // A static catalog id.
    let r = w.add(shared_body("brave", "k")).await;
    assert_eq!(r.status(), 409);
    assert_eq!(
        common::admin_error_message(r).await,
        "this name is a static catalog credential id"
    );
    // An existing user service of any owner.
    let user = common::insert_user(&w.pool, "alice").await.0;
    seed_service(
        &w.pool,
        &SeedService {
            id: Uuid::new_v4(),
            name: "mine",
            owner: Some(user),
            scope: "per_user",
            status: "active",
            shared_secret: None,
        },
    )
    .await;
    let r = w.add(shared_body("mine", "k")).await;
    assert_eq!(r.status(), 409);
    assert_eq!(
        common::admin_error_message(r).await,
        "a user service already has this name"
    );
    // A duplicate operator service.
    assert_eq!(w.add(shared_body("acme", "k")).await.status(), 201);
    let r = w.add(shared_body("acme", "k")).await;
    assert_eq!(r.status(), 409);
    assert_eq!(
        common::admin_error_message(r).await,
        "a service with this name already exists"
    );
}

#[tokio::test]
async fn every_route_needs_a_session_and_the_admin_services_grant() {
    let w = world().await;
    let id = Uuid::new_v4();
    let calls: Vec<(reqwest::Method, String, Value)> = vec![
        (reqwest::Method::GET, "/admin/services".into(), json!({})),
        (
            reqwest::Method::POST,
            "/admin/services".into(),
            shared_body("x", "k"),
        ),
        (
            reqwest::Method::DELETE,
            format!("/admin/services/{id}"),
            json!({}),
        ),
        (
            reqwest::Method::POST,
            format!("/admin/services/{id}/approve"),
            json!({}),
        ),
        (
            reqwest::Method::POST,
            format!("/admin/services/{id}/reject"),
            json!({}),
        ),
        (
            reqwest::Method::POST,
            format!("/admin/services/{id}/disable"),
            json!({}),
        ),
    ];
    for (m, p, body) in &calls {
        let r = w
            .http
            .request(m.clone(), w.url(p))
            .json(body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401, "{m} {p}");
    }
    insert_local_user(&w.pool, "nobody", PW).await;
    let t = http_login(w.addr, "nobody", PW).await;
    for (m, p, body) in &calls {
        let r = w
            .http
            .request(m.clone(), w.url(p))
            .bearer_auth(&t)
            .json(body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403, "{m} {p}");
    }
    // A user with only admin:secrets cannot manage services either.
    let only_secrets = insert_local_user(&w.pool, "secretsonly", PW).await;
    grant_role_verb(
        &w.pool,
        "user",
        &only_secrets.to_string(),
        "admin",
        "admin:secrets",
    )
    .await;
    let t2 = http_login(w.addr, "secretsonly", PW).await;
    let r = w
        .http
        .get(w.url("/admin/services"))
        .bearer_auth(&t2)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
}

#[tokio::test]
async fn host_port_path_and_position_are_immutable_there_is_no_update_route() {
    let w = world().await;
    w.secret("k").await;
    let v: Value = w.add(shared_body("acme", "k")).await.json().await.unwrap();
    let id = v["id"].as_str().unwrap();
    for m in [reqwest::Method::PUT, reqwest::Method::PATCH] {
        let r = w
            .http
            .request(m.clone(), w.url(&format!("/admin/services/{id}")))
            .bearer_auth(&w.token)
            .json(&json!({ "host": "evil.test" }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 405, "{m}");
    }
}

#[tokio::test]
async fn approve_reject_and_disable_follow_the_state_machine() {
    let w = world().await;
    let owner = common::insert_user(&w.pool, "alice").await.0;
    let mk = |name: &'static str, status: &'static str| {
        let id = Uuid::new_v4();
        (
            id,
            SeedService {
                id,
                name,
                owner: Some(owner),
                scope: "per_user",
                status,
                shared_secret: None,
            },
        )
    };
    let (pending, s) = mk("p1", "pending");
    seed_service(&w.pool, &s).await;
    let (pending2, s) = mk("p2", "pending");
    seed_service(&w.pool, &s).await;
    let (disabled, s) = mk("d1", "disabled");
    seed_service(&w.pool, &s).await;
    let (active, s) = mk("a1", "active");
    seed_service(&w.pool, &s).await;
    let (rejected, s) = mk("r1", "rejected");
    seed_service(&w.pool, &s).await;

    // approve: pending|disabled -> active
    assert_eq!(
        w.post(&format!("/admin/services/{pending}/approve"))
            .await
            .status(),
        200
    );
    assert_eq!(
        w.status_of(&pending.to_string()).await.as_deref(),
        Some("active")
    );
    assert_eq!(
        w.post(&format!("/admin/services/{disabled}/approve"))
            .await
            .status(),
        200
    );
    assert_eq!(
        w.status_of(&disabled.to_string()).await.as_deref(),
        Some("active")
    );
    assert_eq!(
        w.post(&format!("/admin/services/{active}/approve"))
            .await
            .status(),
        409,
        "already active"
    );
    assert_eq!(
        w.post(&format!("/admin/services/{rejected}/approve"))
            .await
            .status(),
        409,
        "a rejected service cannot be approved"
    );
    // reject: pending -> rejected
    assert_eq!(
        w.post(&format!("/admin/services/{pending2}/reject"))
            .await
            .status(),
        200
    );
    assert_eq!(
        w.status_of(&pending2.to_string()).await.as_deref(),
        Some("rejected")
    );
    assert_eq!(
        w.post(&format!("/admin/services/{active}/reject"))
            .await
            .status(),
        409,
        "only pending can be rejected"
    );
    // disable: pending|active -> disabled
    assert_eq!(
        w.post(&format!("/admin/services/{active}/disable"))
            .await
            .status(),
        200
    );
    assert_eq!(
        w.status_of(&active.to_string()).await.as_deref(),
        Some("disabled")
    );
    assert_eq!(
        w.post(&format!("/admin/services/{active}/disable"))
            .await
            .status(),
        409
    );
    // unknown id
    assert_eq!(
        w.post(&format!("/admin/services/{}/approve", Uuid::new_v4()))
            .await
            .status(),
        404
    );
}

#[tokio::test]
async fn list_filters_by_owner_operator_and_status() {
    let w = world().await;
    w.secret("k").await;
    assert_eq!(w.add(shared_body("op1", "k")).await.status(), 201);
    let alice = common::insert_user(&w.pool, "alice").await.0;
    let bob = common::insert_user(&w.pool, "bob").await.0;
    for (name, owner, status) in [
        ("a1", alice, "active"),
        ("a2", alice, "pending"),
        ("b1", bob, "active"),
    ] {
        seed_service(
            &w.pool,
            &SeedService {
                id: Uuid::new_v4(),
                name,
                owner: Some(owner),
                scope: "per_user",
                status,
                shared_secret: None,
            },
        )
        .await;
    }
    let names = |v: &Value| -> Vec<String> {
        let mut n: Vec<String> = v
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap().to_string())
            .collect();
        n.sort();
        n
    };
    assert_eq!(names(&w.list("").await), ["a1", "a2", "b1", "op1"]);
    assert_eq!(names(&w.list("?user=alice").await), ["a1", "a2"]);
    assert_eq!(names(&w.list("?operator=true").await), ["op1"]);
    assert_eq!(names(&w.list("?status=pending").await), ["a2"]);
    assert_eq!(names(&w.list("?user=alice&status=active").await), ["a1"]);
    let listed = w.list("?user=alice").await;
    assert_eq!(listed[0]["user"]["username"], "alice");
    for bad in [
        "?status=bogus",
        "?user=nobody-here",
        "?user=alice&operator=true",
    ] {
        let r = w
            .http
            .get(w.url(&format!("/admin/services{bad}")))
            .bearer_auth(&w.token)
            .send()
            .await
            .unwrap();
        assert!(
            r.status() == 400 || r.status() == 404,
            "{bad} -> {}",
            r.status()
        );
    }
}

#[tokio::test]
async fn delete_removes_a_template_and_all_its_user_keys_and_answers_202_while_the_backend_is_down()
{
    let w = world().await;
    let alice = common::insert_user(&w.pool, "alice").await.0;
    let v: Value = w
        .add(json!({ "name": "crm", "url": "https://crm.acme.test", "auth": "bearer", "per_user": true }))
        .await
        .json()
        .await
        .unwrap();
    let id = v["id"].as_str().unwrap().to_string();
    common::seed_user_secret(&w.pool, alice, &id).await;
    w.writer.seed(Some(alice), &id, "k", None);

    w.writer
        .set_failure(Some(SecretWriteError::Unavailable("down".into())));
    let r = w
        .http
        .delete(w.url(&format!("/admin/services/{id}")))
        .bearer_auth(&w.token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 202);
    assert_eq!(w.status_of(&id).await.as_deref(), Some("deleting"));
    assert!(w.writer.contains(Some(alice), &id));

    w.writer.set_failure(None);
    let r = w
        .http
        .delete(w.url(&format!("/admin/services/{id}")))
        .bearer_auth(&w.token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    assert_eq!(w.status_of(&id).await, None);
    assert!(!w.writer.contains(Some(alice), &id));
    let r = w
        .http
        .delete(w.url(&format!("/admin/services/{id}")))
        .bearer_auth(&w.token)
        .send()
        .await
        .unwrap();
    // The repeat of a delete is 204.
    assert_eq!(r.status(), 204);
}

#[tokio::test]
async fn a_deleted_shared_service_frees_its_secret_for_removal() {
    let w = world().await;
    w.secret("k").await;
    let v: Value = w.add(shared_body("acme", "k")).await.json().await.unwrap();
    let del = |name: &str| {
        w.http
            .delete(w.url(&format!("/admin/secrets/{name}")))
            .bearer_auth(&w.token)
            .send()
    };
    assert_eq!(del("k").await.unwrap().status(), 409, "referenced");
    let id = v["id"].as_str().unwrap();
    let r = w
        .http
        .delete(w.url(&format!("/admin/services/{id}")))
        .bearer_auth(&w.token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    assert_eq!(del("k").await.unwrap().status(), 204);
}

#[tokio::test]
async fn mutations_write_audit_rows() {
    let w = world().await;
    w.secret("k").await;
    let v: Value = w.add(shared_body("acme", "k")).await.json().await.unwrap();
    let id = v["id"].as_str().unwrap().to_string();
    assert_eq!(
        w.post(&format!("/admin/services/{id}/disable"))
            .await
            .status(),
        200
    );
    assert_eq!(
        w.post(&format!("/admin/services/{id}/approve"))
            .await
            .status(),
        200
    );
    let r = w
        .http
        .delete(w.url(&format!("/admin/services/{id}")))
        .bearer_auth(&w.token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let reasons: Vec<String> = sqlx::query_scalar(
        "SELECT reason FROM authz_audit WHERE verb = 'admin' AND resource = $1 ORDER BY id",
    )
    .bind(format!("service:{id}"))
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert_eq!(reasons.len(), 4, "{reasons:?}");
    assert!(reasons[0].starts_with("create"), "{reasons:?}");
    assert!(
        reasons[1].starts_with("disable") && reasons[2].starts_with("approve"),
        "{reasons:?}"
    );
    assert!(reasons[3].starts_with("delete"), "{reasons:?}");
}

#[tokio::test]
async fn the_startup_check_reports_a_service_named_like_a_catalog_id() {
    use kubeclaw_coordinator::secrets::names::catalog_collisions;
    let w = world().await;
    let catalog = catalog_with("brave");
    assert!(catalog_collisions(&w.pool, &catalog)
        .await
        .unwrap()
        .is_empty());
    // Possible only by bypassing the route (e.g. a catalog edit after the service existed).
    seed_service(
        &w.pool,
        &SeedService {
            id: Uuid::new_v4(),
            name: "brave",
            owner: None,
            scope: "per_user",
            status: "active",
            shared_secret: None,
        },
    )
    .await;
    assert_eq!(
        catalog_collisions(&w.pool, &catalog).await.unwrap(),
        ["brave"]
    );
    assert!(catalog_collisions(&w.pool, &Catalog::default())
        .await
        .unwrap()
        .is_empty());
}

async fn fail_trigger(pool: &PgPool, event: &str) {
    sqlx::query("CREATE FUNCTION boom() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected store failure'; END $$")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(&format!(
        "CREATE TRIGGER boom BEFORE {event} ON service FOR EACH ROW EXECUTE FUNCTION boom()"
    ))
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_store_failure_before_the_row_is_marked_is_a_500_not_a_fake_deleting() {
    let w = world().await;
    let v: Value = w
        .add(json!({ "name": "crm", "url": "https://crm.acme.test", "auth": "bearer", "per_user": true }))
        .await
        .json()
        .await
        .unwrap();
    let id = v["id"].as_str().unwrap().to_string();
    fail_trigger(&w.pool, "UPDATE").await; // set_service_status(.., Deleting) fails
    let r = w
        .http
        .delete(w.url(&format!("/admin/services/{id}")))
        .bearer_auth(&w.token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 500);
    assert_eq!(
        common::admin_error(r).await["code"],
        "internal_error",
        "generic body"
    );
    assert_eq!(
        w.status_of(&id).await.as_deref(),
        Some("active"),
        "the row was never marked, so it must not look deleting"
    );
    let reasons: Vec<String> =
        sqlx::query_scalar("SELECT reason FROM authz_audit WHERE resource = $1")
            .bind(format!("service:{id}"))
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert!(
        reasons.iter().all(|r| !r.starts_with("delete")),
        "no delete audit row: {reasons:?}"
    );
}

#[tokio::test]
async fn a_store_failure_after_the_row_is_marked_is_202_and_audited_as_a_database_error() {
    let w = world().await;
    let v: Value = w
        .add(json!({ "name": "crm", "url": "https://crm.acme.test", "auth": "bearer", "per_user": true }))
        .await
        .json()
        .await
        .unwrap();
    let id = v["id"].as_str().unwrap().to_string();
    fail_trigger(&w.pool, "DELETE").await; // the final delete_service_row fails after the mark
    let r = w
        .http
        .delete(w.url(&format!("/admin/services/{id}")))
        .bearer_auth(&w.token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 202);
    assert_eq!(
        w.status_of(&id).await.as_deref(),
        Some("deleting"),
        "the reaper retries a marked row"
    );
    let reasons: Vec<String> =
        sqlx::query_scalar("SELECT reason FROM authz_audit WHERE resource = $1 ORDER BY id")
            .bind(format!("service:{id}"))
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert!(
        reasons
            .iter()
            .any(|r| r == "delete pending (database error after marking deleting)"),
        "{reasons:?}"
    );
}

/// A writer whose `delete` makes a service start referencing the secret mid-flight.
struct RacingWriter {
    inner: FakeSecretWriter,
    pool: PgPool,
}

#[async_trait::async_trait]
impl kubeclaw_coordinator::secrets::writer::SecretWriter for RacingWriter {
    async fn put(
        &self,
        owner: Option<Uuid>,
        key: &str,
        value: zeroize::Zeroizing<String>,
        binding: Option<kubeclaw_broker::secrets::HostBinding>,
    ) -> Result<u64, SecretWriteError> {
        self.inner.put(owner, key, value, binding).await
    }
    async fn delete(&self, owner: Option<Uuid>, key: &str) -> Result<(), SecretWriteError> {
        let r = self.inner.delete(owner, key).await;
        seed_service(
            &self.pool,
            &SeedService {
                id: Uuid::new_v4(),
                name: "raced",
                owner: None,
                scope: "shared",
                status: "active",
                shared_secret: Some(key),
            },
        )
        .await;
        r
    }
}

#[tokio::test]
async fn a_service_appearing_during_the_secret_delete_gets_a_distinct_409_saying_the_value_is_gone()
{
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let admin = insert_local_user(&pool, "root", PW).await;
    grant_role_verb(&pool, "user", &admin.to_string(), "admin", "admin:secrets").await;
    let writer = Arc::new(RacingWriter {
        inner: FakeSecretWriter::new(),
        pool: pool.clone(),
    });
    let addr = spawn_admin_server_full(
        pool.clone(),
        writer.clone(),
        SecretsConfig {
            backend: BackendKind::Kubernetes,
            ..SecretsConfig::default()
        },
        Catalog::default(),
    )
    .await;
    let token = http_login(addr, "root", PW).await;
    let http = reqwest::Client::new();
    let r = http
        .put(format!("http://{addr}/admin/secrets/k"))
        .bearer_auth(&token)
        .json(&json!({ "value": "v" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let r = http
        .delete(format!("http://{addr}/admin/secrets/k"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);
    let body = common::admin_error_message(r).await;
    assert_eq!(body, kubeclaw_coordinator::admin::RACED_BODY);
    assert!(
        !body.starts_with("referenced by"),
        "distinct from the pre-check conflict"
    );
    assert!(
        !writer.inner.contains(None, "k"),
        "the backend value really is gone"
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM secret_meta WHERE key = 'k'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 1, "the metadata row is kept");
}

/// F1: the `file` backend cannot store a managed key, so both operator shapes are refused up front, creating nothing.
#[tokio::test]
async fn f1_file_backend_refuses_shared_and_template_services_up_front() {
    let w = world_on(BackendKind::File).await;
    for body in [
        shared_body("acme", "acme-key"),
        json!({ "name": "crm", "url": "https://crm.acme.test", "auth": "bearer", "per_user": true }),
    ] {
        let r = w.add(body).await;
        assert_eq!(r.status(), 409);
        let e = common::admin_error(r).await;
        assert_eq!(e["code"], "backend_cannot_store_keys");
        let msg = e["message"].as_str().unwrap();
        assert!(msg.contains("this deployment cannot store keys"), "{msg}");
        assert!(msg.contains("KUBECLAW_SECRET_BACKEND"), "{msg}");
    }
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM service")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

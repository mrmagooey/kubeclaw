//! `/admin/secrets` (spec 5.5): shared managed and external secrets, against real Postgres and a `FakeSecretWriter`.

mod common;

use std::sync::Arc;

use common::{grant_role, http_login, shared_log_buf, spawn_admin_server_with_secrets};
use kubeclaw_coordinator::secrets::writer::{FakeSecretWriter, SecretWriteError, SecretWriter};
use kubeclaw_coordinator::secrets::{BackendKind, SecretsConfig, VaultManagedArea};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const SENTINEL: &str = "sk-live-SENTINEL-9f3a";
const PW: &str = "correct-horse-battery-1";

struct World {
    addr: std::net::SocketAddr,
    token: String,
    writer: Arc<FakeSecretWriter>,
    pool: PgPool,
    http: reqwest::Client,
    _guard: kubeclaw_test_support::Guard,
}

async fn insert_local_user(pool: &PgPool, username: &str, password: &str) -> Uuid {
    use argon2::password_hash::rand_core::OsRng;
    use argon2::password_hash::{PasswordHasher, SaltString};
    use argon2::Argon2;
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .unwrap()
        .to_string();
    sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2) RETURNING id"#,
    )
    .bind(username)
    .bind(&hash)
    .fetch_one(pool)
    .await
    .expect("insert local user")
}

fn cfg(backend: BackendKind) -> SecretsConfig {
    SecretsConfig {
        backend,
        vault_area: (backend == BackendKind::Vault)
            .then(|| VaultManagedArea::new("secret", "kubeclaw").unwrap()),
        ..SecretsConfig::default()
    }
}

async fn world_with(writer: FakeSecretWriter, config: SecretsConfig) -> World {
    shared_log_buf();
    let (pool, guard) = kubeclaw_test_support::fresh_db().await;
    let admin = insert_local_user(&pool, "root", PW).await;
    grant_role(&pool, "user", &admin.to_string(), "admin", "admin:secrets").await;
    let writer = Arc::new(writer);
    let addr = spawn_admin_server_with_secrets(pool.clone(), writer.clone(), config).await;
    let token = http_login(addr, "root", PW).await;
    World {
        addr,
        token,
        writer,
        pool,
        http: reqwest::Client::new(),
        _guard: guard,
    }
}

async fn world() -> World {
    world_with(FakeSecretWriter::new(), cfg(BackendKind::Kubernetes)).await
}

impl World {
    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
    async fn put(&self, name: &str, value: &str) -> reqwest::Response {
        self.http
            .put(self.url(&format!("/admin/secrets/{name}")))
            .bearer_auth(&self.token)
            .json(&json!({ "value": value }))
            .send()
            .await
            .unwrap()
    }
    async fn get(&self, name: &str) -> reqwest::Response {
        self.http
            .get(self.url(&format!("/admin/secrets/{name}")))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap()
    }
    async fn register(&self, name: &str, external_ref: &str) -> reqwest::Response {
        self.http
            .post(self.url("/admin/secrets"))
            .bearer_auth(&self.token)
            .json(&json!({ "name": name, "external_ref": external_ref }))
            .send()
            .await
            .unwrap()
    }
    async fn delete(&self, name: &str) -> reqwest::Response {
        self.http
            .delete(self.url(&format!("/admin/secrets/{name}")))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap()
    }
    /// The list envelope's `items`, split back into the shared secrets and the per-owner counts.
    async fn list(&self) -> Value {
        let body: Value = self
            .http
            .get(self.url("/admin/secrets"))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(body["next_cursor"].is_null());
        let of_kind = |kind: &str| -> Vec<Value> {
            body["items"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|i| i["kind"] == kind)
                .cloned()
                .collect()
        };
        json!({ "shared": of_kind("shared"), "per_user": of_kind("per_user") })
    }
    async fn meta_rows(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM secret_meta")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn put_list_delete_round_trips_and_never_returns_the_value() {
    let w = world().await;
    let put = w.put("acme-key", SENTINEL).await;
    assert_eq!(put.status(), 201);
    let body: Value = put.json().await.unwrap();
    assert_eq!(
        (
            body["name"].clone(),
            body["version"].clone(),
            body["mode"].clone(),
            body["kind"].clone()
        ),
        (
            json!("acme-key"),
            json!(1),
            json!("managed"),
            json!("shared")
        ),
        "a PUT returns the stored resource (the same metadata a GET returns)"
    );
    assert!(body["updated_by"]["username"].is_string());
    let fetched = w.get("acme-key").await;
    assert_eq!(fetched.status(), 200);
    let fetched: Value = fetched.json().await.unwrap();
    assert_eq!(fetched["version"], 1);
    assert!(
        !fetched.to_string().contains(SENTINEL),
        "GET never returns the value"
    );
    assert!(w.writer.contains(None, "acme-key"));
    assert_eq!(
        w.writer.held_sha256(None, "acme-key"),
        Some(FakeSecretWriter::fingerprint(SENTINEL)),
        "the writer received exactly the value that was sent"
    );

    let listed = w.list().await;
    assert_eq!(listed["shared"].as_array().unwrap().len(), 1);
    assert_eq!(listed["shared"][0]["name"], "acme-key");
    assert_eq!(listed["shared"][0]["mode"], "managed");
    assert_eq!(listed["shared"][0]["version"], 1);
    assert!(listed["shared"][0]["external_ref"].is_null());
    assert!(!listed.to_string().contains(SENTINEL));

    assert_eq!(w.delete("acme-key").await.status(), 204);
    assert!(
        !w.writer.contains(None, "acme-key"),
        "the backend value is deleted"
    );
    assert_eq!(w.meta_rows().await, 0);
    // The repeat of a delete is 204.
    assert_eq!(w.delete("acme-key").await.status(), 204);
}

#[tokio::test]
async fn put_twice_bumps_the_version_the_broker_chose() {
    let w = world().await;
    assert_eq!(
        w.put("k1", "first").await.json::<Value>().await.unwrap()["version"],
        1
    );
    assert_eq!(
        w.put("k1", "second").await.json::<Value>().await.unwrap()["version"],
        2
    );
    let listed = w.list().await;
    assert_eq!(listed["shared"][0]["version"], 2);
    assert_eq!(
        w.writer.held_sha256(None, "k1"),
        Some(FakeSecretWriter::fingerprint("second"))
    );
}

#[tokio::test]
async fn every_route_needs_a_session_and_the_admin_secrets_grant() {
    let w = world().await;
    // Each request carries a body its handler accepts, so the refusal below is the authorization one, not a body rejection.
    let calls: Vec<(reqwest::Method, &str, Value)> = vec![
        (reqwest::Method::GET, "/admin/secrets", json!({})),
        (
            reqwest::Method::POST,
            "/admin/secrets",
            json!({ "name": "x", "external_ref": "k8s:a#b" }),
        ),
        (
            reqwest::Method::PUT,
            "/admin/secrets/x",
            json!({ "value": "v" }),
        ),
        (reqwest::Method::DELETE, "/admin/secrets/x", json!({})),
    ];
    // No token.
    for (m, p, body) in &calls {
        let r = w
            .http
            .request(m.clone(), w.url(p))
            .json(body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401, "{m} {p} without a token");
    }
    // A logged-in user with no admin:secrets grant.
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
        assert_eq!(r.status(), 403, "{m} {p} without the grant");
    }
    assert!(
        w.writer.calls().is_empty(),
        "a refused call never reaches the writer"
    );
    // Positive control: the same requests succeed for the granted admin.
    assert_eq!(w.put("x", "v").await.status(), 201);
    assert_eq!(w.register("y", "k8s:a#b").await.status(), 201);
}

#[tokio::test]
async fn the_file_backend_answers_backend_read_only_and_writes_no_metadata() {
    let w = world_with(FakeSecretWriter::read_only(), cfg(BackendKind::File)).await;
    let r = w.put("acme-key", SENTINEL).await;
    assert_eq!(r.status(), 409);
    let e = common::admin_error(r).await;
    assert_eq!(e["code"], "backend_read_only");
    assert!(
        e["message"]
            .as_str()
            .unwrap()
            .contains("KUBECLAW_SECRET_BACKEND"),
        "the message names the setting to change: {e}"
    );
    assert_eq!(w.meta_rows().await, 0);
}

#[tokio::test]
async fn an_unavailable_store_is_503_and_changes_nothing() {
    let w = world().await;
    assert_eq!(w.put("keep", "v1").await.status(), 201);
    w.writer
        .set_failure(Some(SecretWriteError::Unavailable("vault down".into())));
    let r = w.put("keep", "v2").await;
    assert_eq!(r.status(), 503);
    assert_eq!(
        common::admin_error(r).await["code"],
        "secret_store_unavailable"
    );
    let listed = w.list().await;
    assert_eq!(
        listed["shared"][0]["version"], 1,
        "the metadata still says v1"
    );

    let d = w.delete("keep").await;
    assert_eq!(d.status(), 503);
    assert_eq!(
        w.meta_rows().await,
        1,
        "a failed backend delete leaves the metadata row for a retry"
    );
    w.writer.set_failure(None);
    assert_eq!(w.delete("keep").await.status(), 204);
}

#[tokio::test]
async fn a_refusing_broker_is_a_502_with_a_fixed_body() {
    let w = world().await;
    // A distinct marker: this detail is (correctly) logged, so it must not be the value sentinel the P9 log assertion greps for.
    const DETAIL: &str = "broker-refusal-detail-marker";
    w.writer
        .set_failure(Some(SecretWriteError::Refused(DETAIL.to_string())));
    let r = w.put("k", "v").await;
    assert_eq!(r.status(), 502);
    let body = common::admin_error(r).await.to_string();
    assert!(
        !body.contains(DETAIL),
        "the broker's detail text stays in the log: {body}"
    );
}

#[tokio::test]
async fn external_refs_are_registered_listed_and_deleted_without_touching_the_writer() {
    let w = world().await;
    let r = w.register("db-pat", "k8s:acme-creds#token").await;
    assert_eq!(r.status(), 201);
    let listed = w.list().await;
    assert_eq!(listed["shared"][0]["mode"], "external");
    assert_eq!(listed["shared"][0]["external_ref"], "k8s:acme-creds#token");
    // Re-registering an external pointer updates it.
    assert_eq!(w.register("db-pat", "k8s:other#token").await.status(), 200);
    assert_eq!(
        w.list().await["shared"][0]["external_ref"],
        "k8s:other#token"
    );
    assert_eq!(w.delete("db-pat").await.status(), 204);
    assert!(
        w.writer.calls().is_empty(),
        "KubeClaw never writes or deletes a value it does not own: {:?}",
        w.writer.calls()
    );
    assert_eq!(w.meta_rows().await, 0);
}

#[tokio::test]
async fn p5_vault_ref_into_managed_area_refused_at_register() {
    let w = world_with(FakeSecretWriter::new(), cfg(BackendKind::Vault)).await;
    // Traversal never reaches the area check: the broker's parser refuses it as malformed (a 400 as well).
    assert_eq!(
        w.register("stolen", "vault:secret/team/../kubeclaw/shared/x#value")
            .await
            .status(),
        400
    );
    for bad in [
        "vault:secret/kubeclaw/shared/other#value",
        "vault:secret/kubeclaw/users/00000000-0000-0000-0000-000000000001/k#value",
        "vault:secret/KubeClaw/shared/other#value",
        "vault:secret/data/kubeclaw/shared/other#value",
    ] {
        let r = w.register("stolen", bad).await;
        assert_eq!(r.status(), 400, "{bad}");
        assert_eq!(
            common::admin_error_message(r).await,
            "external reference points into the managed secret area"
        );
    }
    assert_eq!(w.meta_rows().await, 0);
    assert_eq!(
        w.register("fine", "vault:secret/team/acme#token")
            .await
            .status(),
        201,
        "positive control: a reference outside the area registers"
    );
}

#[tokio::test]
async fn a_reference_the_active_backend_cannot_read_is_refused() {
    let w = world().await; // kubernetes backend
    let r = w.register("x", "vault:secret/team/acme#token").await;
    assert_eq!(r.status(), 400);
    assert_eq!(
        common::admin_error_message(r).await,
        "external reference kind does not match the configured secret backend"
    );
    // A malformed reference carries the parser's text, which names the expected syntax.
    let r = w.register("x", "k8s:no-key-separator").await;
    assert_eq!(r.status(), 400);
    let e = common::admin_error(r).await;
    assert_eq!(e["code"], "invalid_external_ref");
    assert_eq!(e["field"], "external_ref");
    assert!(
        e["message"]
            .as_str()
            .unwrap()
            .contains("expected k8s:<name>#<key>"),
        "{e}"
    );
    assert_eq!(w.register("x", "garbage").await.status(), 400);
}

#[tokio::test]
async fn managed_and_external_do_not_overwrite_each_other() {
    let w = world().await;
    assert_eq!(w.put("m", "v").await.status(), 201);
    assert_eq!(w.register("m", "k8s:a#b").await.status(), 409);
    assert_eq!(w.register("e", "k8s:a#b").await.status(), 201);
    assert_eq!(w.put("e", "v").await.status(), 409);
    assert!(!w.writer.contains(None, "e"));
}

#[tokio::test]
async fn delete_is_refused_while_a_service_references_the_secret() {
    let w = world().await;
    assert_eq!(w.put("acme-key", "v").await.status(), 201);
    sqlx::query(
        "INSERT INTO service (id, name, owner_user_id, scope, host, port, path_prefix, position, shared_secret, status, created_by, created_at, updated_at) \
         VALUES ($1, 'acme', NULL, 'shared', 'api.acme.test', 443, '', '{\"type\":\"bearer\"}'::jsonb, 'acme-key', 'active', 'test', now(), now())",
    )
    .bind(Uuid::new_v4())
    .execute(&w.pool)
    .await
    .unwrap();
    let r = w.delete("acme-key").await;
    assert_eq!(r.status(), 409);
    assert!(w.writer.contains(None, "acme-key"), "nothing was deleted");
    assert_eq!(w.meta_rows().await, 1);
    sqlx::query("DELETE FROM service")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(w.delete("acme-key").await.status(), 204);
}

#[tokio::test]
async fn value_size_bounds_and_names_are_validated_before_the_writer() {
    let w = world().await;
    assert_eq!(w.put("k", "").await.status(), 400);
    assert_eq!(w.put("k", &"a".repeat(8193)).await.status(), 400);
    assert_eq!(
        w.put("k", &"a".repeat(8192)).await.status(),
        201,
        "8192 bytes is the maximum"
    );
    for bad in ["Upper", "has.dot", "-lead", "a b", &"a".repeat(64)] {
        let r = w.put(bad, "v").await;
        assert_eq!(r.status(), 400, "{bad}");
    }
    let r = w
        .http
        .put(w.url("/admin/secrets/extra"))
        .bearer_auth(&w.token)
        .json(&json!({ "value": "v", "binding": { "host": "x", "port": 1 } }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.status(),
        400,
        "unknown fields (a shared write forbids a binding) are refused"
    );
    assert_eq!(
        w.writer.calls().len(),
        1,
        "only the one valid write reached the writer"
    );
}

#[tokio::test]
async fn a_multi_line_value_is_stored_verbatim() {
    let w = world().await;
    let pem = "-----BEGIN KEY-----\nabc\ndef\n-----END KEY-----\n";
    assert_eq!(w.put("pem", pem).await.status(), 201);
    assert_eq!(
        w.writer.held_sha256(None, "pem"),
        Some(FakeSecretWriter::fingerprint(pem))
    );
}

#[tokio::test]
async fn mutations_write_audit_rows_without_the_value() {
    let w = world().await;
    assert_eq!(w.put("acme-key", SENTINEL).await.status(), 201);
    assert_eq!(w.register("ext", "k8s:a#b").await.status(), 201);
    assert_eq!(w.delete("acme-key").await.status(), 204);
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT verb, resource, verdict, reason FROM authz_audit WHERE verb = 'admin' AND resource LIKE 'secret:%' ORDER BY id",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert_eq!(rows[0].1, "secret:shared:acme-key");
    assert!(rows[0].3.starts_with("put"), "{rows:?}");
    assert_eq!(rows[1].1, "secret:shared:ext");
    assert!(rows[1].3.starts_with("register"), "{rows:?}");
    assert_eq!(rows[2].1, "secret:shared:acme-key");
    assert!(rows[2].3.starts_with("delete"), "{rows:?}");
    assert!(!format!("{rows:?}").contains(SENTINEL));
}

/// P9: no route response, error body, audit row or log line carries a value.
#[tokio::test]
async fn p9_no_route_response_or_log_line_carries_the_value() {
    let w = world().await;
    let mut bodies = Vec::new();
    for r in [
        w.put("p9-key", SENTINEL).await,
        w.put("p9-key", SENTINEL).await,
        w.put("Bad Name", SENTINEL).await,
        w.register("p9-ext", "k8s:a#b").await,
    ] {
        bodies.push(r.text().await.unwrap());
    }
    bodies.push(w.list().await.to_string());
    w.writer
        .set_failure(Some(SecretWriteError::Unavailable("down".into())));
    bodies.push(w.put("p9-key", SENTINEL).await.text().await.unwrap());
    bodies.push(w.delete("p9-key").await.text().await.unwrap());
    for b in &bodies {
        assert!(
            !b.contains(SENTINEL),
            "a response body carried the value: {b}"
        );
    }
    let log = String::from_utf8_lossy(&shared_log_buf().lock().unwrap()).to_string();
    assert!(
        log.contains("admin secret put"),
        "positive control: the put log line was captured"
    );
    assert!(!log.contains(SENTINEL), "a log line carried the value");
}

/// A metadata write that fails AFTER the backend accepted the value must not be a bare 500: the response says the value is stored
/// and the request is retryable, the failure is logged (name and version, never the value), and the retry converges.
#[tokio::test]
async fn a_metadata_failure_after_a_successful_put_is_distinct_logged_and_retryable() {
    let w = world().await;
    sqlx::raw_sql(
        "CREATE FUNCTION secret_meta_boom() RETURNS trigger AS $$ BEGIN RAISE EXCEPTION 'injected metadata failure'; END $$ LANGUAGE plpgsql; \
         CREATE TRIGGER secret_meta_boom BEFORE INSERT OR UPDATE ON secret_meta FOR EACH ROW EXECUTE FUNCTION secret_meta_boom();",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    let r = w.put("stranded-key", SENTINEL).await;
    assert_eq!(r.status(), 500);
    let e = common::admin_error(r).await;
    let body = e["message"].as_str().unwrap().to_string();
    assert_eq!(body, kubeclaw_coordinator::admin::STRANDED_BODY);
    assert!(!body.contains(SENTINEL));
    assert!(
        w.writer.contains(None, "stranded-key"),
        "positive control: the backend really did accept the value"
    );
    assert_eq!(w.meta_rows().await, 0);
    let log = String::from_utf8_lossy(&shared_log_buf().lock().unwrap()).to_string();
    assert!(
        log.contains("recording its metadata failed") && log.contains("stranded-key"),
        "the stranded write is logged with its name"
    );
    assert!(!log.contains(SENTINEL));

    sqlx::raw_sql("DROP TRIGGER secret_meta_boom ON secret_meta")
        .execute(&w.pool)
        .await
        .unwrap();
    let retry = w.put("stranded-key", SENTINEL).await;
    assert_eq!(retry.status(), 201, "the same request converges");
    assert_eq!(w.meta_rows().await, 1);
    assert_eq!(w.list().await["shared"][0]["name"], "stranded-key");
}

/// A writer that, while the backend write is "in flight", lets an external register for the same name commit: exactly the
/// interleaving the pre-check cannot see. Delegates the actual put to the fake.
struct RacingWriter {
    inner: FakeSecretWriter,
    pool: PgPool,
}

#[async_trait::async_trait]
impl SecretWriter for RacingWriter {
    async fn put(
        &self,
        owner: Option<Uuid>,
        key: &str,
        value: zeroize::Zeroizing<String>,
        binding: Option<kubeclaw_broker::secrets::HostBinding>,
    ) -> Result<u64, SecretWriteError> {
        let v = self.inner.put(owner, key, value, binding).await?;
        kubeclaw_store::secret_meta::upsert_external_secret_meta(
            &self.pool,
            key,
            "k8s:raced#k",
            "admin:racer",
        )
        .await
        .unwrap()
        .expect("the racer registers first");
        Ok(v)
    }
    async fn delete(&self, owner: Option<Uuid>, key: &str) -> Result<(), SecretWriteError> {
        self.inner.delete(owner, key).await
    }
}

#[tokio::test]
async fn a_put_losing_the_race_to_an_external_register_is_a_409_and_logged_and_leaves_the_pointer()
{
    shared_log_buf();
    let (pool, _guard) = kubeclaw_test_support::fresh_db().await;
    let admin = insert_local_user(&pool, "root", PW).await;
    grant_role(&pool, "user", &admin.to_string(), "admin", "admin:secrets").await;
    let writer = Arc::new(RacingWriter {
        inner: FakeSecretWriter::new(),
        pool: pool.clone(),
    });
    let addr =
        spawn_admin_server_with_secrets(pool.clone(), writer.clone(), cfg(BackendKind::Kubernetes))
            .await;
    let token = http_login(addr, "root", PW).await;
    let r = reqwest::Client::new()
        .put(format!("http://{addr}/admin/secrets/raced-name"))
        .bearer_auth(&token)
        .json(&json!({ "value": SENTINEL }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);
    assert!(common::admin_error_message(r)
        .await
        .contains("external reference"));
    assert!(
        writer.inner.contains(None, "raced-name"),
        "positive control: the backend write already happened before the conflict was detected"
    );
    let meta = kubeclaw_store::secret_meta::get_secret_meta(&pool, None, "raced-name")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(meta.mode, kubeclaw_store::secret_meta::SecretMode::External);
    assert_eq!(meta.external_ref.as_deref(), Some("k8s:raced#k"));
    let log = String::from_utf8_lossy(&shared_log_buf().lock().unwrap()).to_string();
    assert!(
        log.contains("may now be orphaned") && log.contains("raced-name"),
        "the orphan risk is logged"
    );
    assert!(!log.contains(SENTINEL));
}

#[tokio::test]
async fn registering_over_a_managed_secret_is_a_409_and_changes_nothing() {
    let w = world().await;
    assert_eq!(w.put("m", "v").await.status(), 201);
    assert_eq!(w.register("m", "k8s:a#b").await.status(), 409);
    let row = &w.list().await["shared"][0];
    assert_eq!(row["mode"], "managed");
    assert_eq!(row["version"], 1);
}

/// Mutations never pin a connection beyond their own work: a burst well above the pool size on one name and on many names
/// all complete (no lock waits, no pool starvation).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_burst_of_concurrent_puts_completes_on_one_name_and_on_many() {
    let w = world().await;
    let w = &w;
    let same: Vec<_> = (0..16)
        .map(|i| async move { w.put("burst", &format!("v{i}")).await })
        .collect();
    let many: Vec<_> = (0..16)
        .map(|i| async move { w.put(&format!("burst-{i}"), "v").await })
        .collect();
    let all = tokio::time::timeout(std::time::Duration::from_secs(25), async {
        let (a, b) = tokio::join!(
            futures::future::join_all(same),
            futures::future::join_all(many)
        );
        a.into_iter()
            .chain(b)
            .map(|r| r.status().as_u16())
            .collect::<Vec<_>>()
    })
    .await
    .expect("the burst must not stall");
    assert!(all.iter().all(|s| *s == 200 || *s == 201), "{all:?}");
    assert_eq!(w.list().await["shared"].as_array().unwrap().len(), 17);
}

impl World {
    async fn list_raw(&self, query: &str) -> reqwest::Response {
        self.http
            .get(self.url(&format!("/admin/secrets{query}")))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap()
    }
    /// Every item (and the cursors followed) of the list under `query`, one entry per page with `limit=1`.
    async fn pages_of_one(&self, kind: Option<&str>, first_cursor: Option<&str>) -> Vec<Value> {
        let mut items = Vec::new();
        let mut cursor = first_cursor.map(str::to_string);
        for _ in 0..20 {
            let mut q = "?limit=1".to_string();
            if let Some(k) = kind {
                q.push_str(&format!("&kind={k}"));
            }
            if let Some(c) = &cursor {
                q.push_str(&format!("&cursor={c}"));
            }
            let r = self.list_raw(&q).await;
            assert_eq!(r.status(), 200);
            let body: Value = r.json().await.unwrap();
            assert!(body["items"].as_array().unwrap().len() <= 1);
            items.extend(body["items"].as_array().unwrap().iter().cloned());
            match body["next_cursor"].as_str() {
                Some(c) => cursor = Some(c.to_string()),
                None => return items,
            }
        }
        panic!("pagination did not end");
    }
}

/// Two shared secrets and per-user keys for two owners (a per-user secret has no admin write route; the user sets it).
async fn mixed_world() -> World {
    let w = world().await;
    assert_eq!(w.put("alpha", "v").await.status(), 201);
    assert_eq!(w.put("beta", "v").await.status(), 201);
    for name in ["owner-one", "owner-two"] {
        let uid = insert_local_user(&w.pool, name, PW).await;
        sqlx::query(
            "INSERT INTO secret_meta (owner_user_id, key, mode, version, updated_by) VALUES ($1, 'svc-a', 'managed', 1, 'test')",
        )
        .bind(uid)
        .execute(&w.pool)
        .await
        .unwrap();
    }
    w
}

fn kinds(items: &[Value]) -> Vec<String> {
    items
        .iter()
        .map(|i| i["kind"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn kind_filter_returns_only_that_kind_and_absent_is_the_unchanged_mixed_list() {
    let w = mixed_world().await;
    let all: Value = w.list_raw("").await.json().await.unwrap();
    assert_eq!(
        kinds(all["items"].as_array().unwrap()),
        ["shared", "shared", "per_user", "per_user"],
        "no filter: the original mixed list, shared first"
    );
    let shared: Value = w.list_raw("?kind=shared").await.json().await.unwrap();
    let names: Vec<_> = shared["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["name"].clone())
        .collect();
    assert_eq!(
        kinds(shared["items"].as_array().unwrap()),
        ["shared", "shared"]
    );
    assert_eq!(names, [json!("alpha"), json!("beta")]);
    let per_user: Value = w.list_raw("?kind=per_user").await.json().await.unwrap();
    assert_eq!(
        kinds(per_user["items"].as_array().unwrap()),
        ["per_user", "per_user"]
    );
    assert!(per_user["items"][0]["count"] == 1 && per_user["items"][0]["user"]["id"].is_string());
}

#[tokio::test]
async fn an_unknown_kind_is_400_invalid_kind_naming_the_field() {
    let w = mixed_world().await;
    for bad in ["bogus", "", "Shared", "user", "shared,per_user"] {
        let r = w.list_raw(&format!("?kind={bad}")).await;
        assert_eq!(r.status(), 400, "{bad:?}");
        let body: Value = r.json().await.unwrap();
        assert_eq!(
            (body["code"].clone(), body["field"].clone()),
            (json!("invalid_kind"), json!("kind")),
            "{bad:?}"
        );
    }
}

#[tokio::test]
async fn kind_filter_paginates_correctly_with_limit_one_and_never_returns_a_wrong_kind() {
    let w = mixed_world().await;
    assert_eq!(
        kinds(&w.pages_of_one(Some("shared"), None).await),
        ["shared", "shared"]
    );
    assert_eq!(
        kinds(&w.pages_of_one(Some("per_user"), None).await),
        ["per_user", "per_user"]
    );
    // Unfiltered limit-1 paging walks across the shared/per-user boundary losing and repeating nothing.
    assert_eq!(
        kinds(&w.pages_of_one(None, None).await),
        ["shared", "shared", "per_user", "per_user"]
    );
}

/// A cursor is a position in the one key order, so it is honoured under either filter: the other kind's cursor never
/// yields a wrong-kind entry (a per-user cursor under `shared` is past every shared key: an empty page; a shared cursor
/// under `per_user` is before every per-user key: the whole per-user list).
#[tokio::test]
async fn a_cursor_from_one_filter_never_surfaces_the_other_kind() {
    let w = mixed_world().await;
    let first_shared: Value = w
        .list_raw("?kind=shared&limit=1")
        .await
        .json()
        .await
        .unwrap();
    let shared_cursor = first_shared["next_cursor"].as_str().unwrap().to_string();
    let first_user: Value = w
        .list_raw("?kind=per_user&limit=1")
        .await
        .json()
        .await
        .unwrap();
    let user_cursor = first_user["next_cursor"].as_str().unwrap().to_string();

    let under_user = w.pages_of_one(Some("per_user"), Some(&shared_cursor)).await;
    assert_eq!(kinds(&under_user), ["per_user", "per_user"]);
    let under_shared = w.pages_of_one(Some("shared"), Some(&user_cursor)).await;
    assert!(under_shared.is_empty(), "{under_shared:?}");
}

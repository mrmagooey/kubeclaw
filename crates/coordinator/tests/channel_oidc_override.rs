//! The channel instance `oidc` override rules at the admin PUT and DELETE: the issuer may not name an install issuer or another
//! instance's override issuer, an ambiguous issuer spelling is refused, and any change to an override needs `admin:roles` on top
//! of `admin:channel_instances`. (The verify-time refusal of a stored row is a unit test next to the verifier.)
//! Fixture helpers are copied from `admin_channel_instances.rs`: each file under `tests/` is its own crate.

use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::oidc_issuer::reserved_issuers;
use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

const INSTALL: &str = "https://install.example";
const ADMIN: &str = "https://admin.example";
const PW: &str = "correct-horse-battery-oidc";

async fn seed_local_user(pool: &PgPool, username: &str) -> PrincipalId {
    use argon2::password_hash::rand_core::OsRng;
    use argon2::password_hash::{PasswordHasher, SaltString};
    let hash = argon2::Argon2::default()
        .hash_password(PW.as_bytes(), &SaltString::generate(&mut OsRng))
        .unwrap()
        .to_string();
    let id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2) RETURNING id"#,
    )
    .bind(username)
    .bind(&hash)
    .fetch_one(pool)
    .await
    .unwrap();
    PrincipalId(id)
}

async fn grant(pool: &PgPool, principal: &PrincipalId, resource: &str) {
    let role_id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(role_id)
        .bind(format!("test-role-{role_id}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'admin', $2)")
        .bind(role_id)
        .bind(resource)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(role_id)
    .bind(principal.0.to_string())
    .execute(pool)
    .await
    .unwrap();
}

struct Fixture {
    pool: PgPool,
    addr: std::net::SocketAddr,
    client: reqwest::Client,
    /// Holds `admin:channel_instances` only.
    plain: String,
    /// Holds `admin:channel_instances` and `admin:roles`.
    roles: String,
    _guard: kubeclaw_test_support::Guard,
}

async fn login(client: &reqwest::Client, addr: std::net::SocketAddr, username: &str) -> String {
    client
        .post(format!("http://{addr}/v1/session"))
        .json(&json!({ "type": "local", "username": username, "password": PW }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn fixture() -> Fixture {
    let (pool, guard) = kubeclaw_test_support::fresh_db().await;
    let plain = seed_local_user(&pool, "ci-plain").await;
    grant(&pool, &plain, "admin:channel_instances").await;
    let roles = seed_local_user(&pool, "ci-roles").await;
    grant(&pool, &roles, "admin:channel_instances").await;
    grant(&pool, &roles, "admin:roles").await;
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ('http', $1, 'brokered', 'none', '{}'::jsonb)",
    )
    .bind(format!("ghcr.io/x/http@sha256:{}", "0".repeat(64)))
    .execute(&pool)
    .await
    .unwrap();
    let state = Arc::new(
        AdminState::new(
            Arc::new(LocalAuthenticator::new(pool.clone())),
            Arc::new(SqlPolicyEngine::new(pool.clone())),
            pool.clone(),
            Arc::new(Catalog { entries: vec![] }),
            Arc::new(ConnectionRegistry::new()),
            KeyRing::generate("k1"),
            Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
            kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
            kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
        )
        .with_reserved_oidc_issuers(reserved_issuers(Some(INSTALL), Some(ADMIN))),
    );
    let app = admin_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = reqwest::Client::new();
    let plain = login(&client, addr, "ci-plain").await;
    let roles = login(&client, addr, "ci-roles").await;
    Fixture {
        pool,
        addr,
        client,
        plain,
        roles,
        _guard: guard,
    }
}

fn override_for(issuer: &str) -> Value {
    json!({"issuer": issuer, "audience": "tenant", "jwks_url": "https://idp.example/jwks"})
}

impl Fixture {
    async fn put(&self, token: &str, id: &str, oidc: Option<Value>) -> (u16, Value) {
        let mut body = json!({"id": id, "type": "http", "config": {}});
        if let Some(o) = oidc {
            body["oidc"] = o;
        }
        let r = self
            .client
            .put(format!("http://{}/admin/channel-instances/{id}", self.addr))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }

    async fn delete(&self, token: &str, id: &str) -> (u16, Value) {
        let r = self
            .client
            .delete(format!("http://{}/admin/channel-instances/{id}", self.addr))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }

    /// The stored override of `id`, written straight to the table (no rule applies).
    async fn seed_override(&self, id: &str, oidc: Option<Value>) {
        sqlx::query(
            "INSERT INTO channel_instance (id, type, config, oidc) VALUES ($1, 'http', '{}'::jsonb, $2) \
             ON CONFLICT (id) DO UPDATE SET oidc = EXCLUDED.oidc",
        )
        .bind(id)
        .bind(oidc)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn stored(&self, id: &str) -> Option<Value> {
        sqlx::query_scalar("SELECT oidc FROM channel_instance WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .unwrap()
            .flatten()
    }
}

const INSTALL_TEXT: &str = "the issuer is the install's own OIDC issuer; an instance override must name a different identity provider";
const ADMIN_TEXT: &str = "the issuer is the admin login issuer; an instance override must name a different identity provider";
const SHARED_TEXT: &str = "the issuer is already used by another channel instance's override";

fn assert_invalid_oidc(got: &(u16, Value), text: &str, what: &str) {
    assert_eq!(got.0, 400, "{what}: {}", got.1);
    assert_eq!(got.1["code"], "invalid_oidc", "{what}: {}", got.1);
    assert_eq!(got.1["message"], text, "{what}: {}", got.1);
    assert_eq!(got.1["field"], "oidc.issuer", "{what}: {}", got.1);
}

#[tokio::test]
async fn an_override_naming_the_install_issuer_is_refused_in_every_spelling() {
    let f = fixture().await;
    for issuer in [
        INSTALL,
        "https://install.example/",
        "https://INSTALL.example",
        "HTTPS://Install.Example:443//",
        "https://install.example.",
        "https://install.example:/",
    ] {
        let got = f.put(&f.roles, "inst", Some(override_for(issuer))).await;
        assert_invalid_oidc(&got, INSTALL_TEXT, issuer);
    }
    assert!(
        f.stored("inst").await.is_none(),
        "a refused PUT stores nothing"
    );
    // A different path or port on the same host is a different issuer.
    for issuer in [
        "https://install.example/tenant",
        "https://install.example:8443",
    ] {
        let got = f.put(&f.roles, "inst", Some(override_for(issuer))).await;
        assert!(matches!(got.0, 200 | 201), "{issuer}: {}", got.1);
        assert_eq!(f.stored("inst").await, Some(override_for(issuer)));
    }
}

#[tokio::test]
async fn an_override_naming_the_admin_issuer_is_refused() {
    let f = fixture().await;
    for issuer in [ADMIN, "https://admin.example/", "HTTPS://ADMIN.example:443"] {
        let got = f.put(&f.roles, "inst", Some(override_for(issuer))).await;
        assert_invalid_oidc(&got, ADMIN_TEXT, issuer);
    }
    assert!(f.stored("inst").await.is_none());
}

#[tokio::test]
async fn an_override_naming_another_instances_override_issuer_is_refused_and_its_own_is_allowed() {
    let f = fixture().await;
    f.seed_override("other", Some(override_for("https://shared.example/")))
        .await;
    for issuer in ["https://shared.example", "HTTPS://Shared.example:443//"] {
        let got = f.put(&f.roles, "inst", Some(override_for(issuer))).await;
        assert_invalid_oidc(&got, SHARED_TEXT, issuer);
    }
    assert!(f.stored("inst").await.is_none());
    // The same instance re-sending its own issuer is allowed.
    f.seed_override("mine", Some(override_for("https://mine.example")))
        .await;
    let got = f
        .put(
            &f.roles,
            "mine",
            Some(override_for("https://mine.example/")),
        )
        .await;
    assert_eq!(got.0, 200, "{}", got.1);
}

#[tokio::test]
async fn an_ambiguous_issuer_is_refused_with_its_own_text() {
    let f = fixture().await;
    for (issuer, text) in [
        (
            "idp.example",
            "oidc.issuer must be an absolute https (or http) URL with a host",
        ),
        (
            "ftp://idp.example",
            "oidc.issuer must be an absolute https (or http) URL with a host",
        ),
        (
            "https://",
            "oidc.issuer must be an absolute https (or http) URL with a host",
        ),
        (
            "https://idp.example/%2e",
            "oidc.issuer must not contain percent-encoding",
        ),
        (
            "https://install%2eexample",
            "oidc.issuer must not contain percent-encoding",
        ),
        (
            "https://user@idp.example",
            "oidc.issuer must not contain userinfo",
        ),
        (
            "https://install.example@evil.example",
            "oidc.issuer must not contain userinfo",
        ),
        (
            "https://idp.example?x=1",
            "oidc.issuer must not carry a query or a fragment",
        ),
        (
            "https://install.example/#f",
            "oidc.issuer must not carry a query or a fragment",
        ),
        (
            "https://idp.ex\u{e4}mple",
            "oidc.issuer must have an ASCII host",
        ),
    ] {
        let got = f.put(&f.roles, "inst", Some(override_for(issuer))).await;
        assert_invalid_oidc(&got, text, issuer);
    }
    assert!(f.stored("inst").await.is_none());
}

#[tokio::test]
async fn changing_an_override_needs_the_roles_grant() {
    let f = fixture().await;
    let existing = override_for("https://existing.example");
    f.seed_override("has", Some(existing.clone())).await;
    f.seed_override("none", None).await;
    let refused = |got: &(u16, Value), what: &str| {
        assert_eq!(got.0, 403, "{what}: {}", got.1);
        assert_eq!(got.1["code"], "escalation_refused", "{what}: {}", got.1);
        assert_eq!(
            got.1["required_permission"], "admin:roles",
            "{what}: {}",
            got.1
        );
    };
    // Set on an instance with none, with and without `groups`.
    refused(
        &f.put(&f.plain, "none", Some(override_for("https://new.example")))
            .await,
        "set",
    );
    let mut with_groups = override_for("https://new.example");
    with_groups["groups"] = json!(true);
    refused(
        &f.put(&f.plain, "none", Some(with_groups.clone())).await,
        "set with groups",
    );
    // Change, re-send unchanged, clear by omitting `oidc`, and delete the instance.
    refused(
        &f.put(
            &f.plain,
            "has",
            Some(override_for("https://changed.example")),
        )
        .await,
        "change",
    );
    refused(
        &f.put(&f.plain, "has", Some(existing.clone())).await,
        "re-send",
    );
    refused(&f.put(&f.plain, "has", None).await, "clear by omission");
    refused(&f.delete(&f.plain, "has").await, "delete");
    // Nothing changed.
    assert_eq!(f.stored("has").await, Some(existing));
    assert_eq!(f.stored("none").await, None);
    // An instance with no override is managed without the roles grant.
    assert_eq!(f.put(&f.plain, "none", None).await.0, 200);
    assert_eq!(f.put(&f.plain, "fresh", None).await.0, 201);
    assert_eq!(f.delete(&f.plain, "fresh").await.0, 204);
}

#[tokio::test]
async fn a_distinct_issuer_override_set_by_a_roles_holder_works_end_to_end() {
    let f = fixture().await;
    let mut o = override_for("https://tenant-idp.example");
    let (status, body) = f.put(&f.roles, "inst", Some(o.clone())).await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(f.stored("inst").await, Some(o.clone()));
    o["groups"] = json!(true);
    assert_eq!(f.put(&f.roles, "inst", Some(o.clone())).await.0, 200);
    assert_eq!(f.stored("inst").await, Some(o));
    // Clearing by omission and deleting need the grant too, and work with it.
    assert_eq!(f.put(&f.roles, "inst", None).await.0, 200);
    assert_eq!(f.stored("inst").await, None);
    f.seed_override("inst", Some(override_for("https://tenant-idp.example")))
        .await;
    assert_eq!(f.delete(&f.roles, "inst").await.0, 204);
}

const ISS_A: &str = "https://a-idp.example";
const ISS_B: &str = "https://b-idp.example";

/// One user holding a membership from each of the two override issuers, the install issuer and a local source.
async fn seed_memberships(f: &Fixture) {
    let id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status) VALUES ('member', 'active') RETURNING id"#,
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let user = PrincipalId(id);
    for (issuer, group) in [(ISS_A, "ga"), (ISS_B, "gb"), (INSTALL, "gi")] {
        kubeclaw_store::identity::reconcile_groups(&f.pool, user, issuer, &[group.to_string()])
            .await
            .unwrap();
    }
    let g: Uuid = sqlx::query_scalar(r#"INSERT INTO "group" (name) VALUES ('gl') RETURNING id"#)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO group_member (group_id, user_id, source) VALUES ($1, $2, 'local')")
        .bind(g)
        .bind(id)
        .execute(&f.pool)
        .await
        .unwrap();
}

async fn sources(f: &Fixture) -> Vec<String> {
    sqlx::query_scalar("SELECT DISTINCT source FROM group_member ORDER BY source")
        .fetch_all(&f.pool)
        .await
        .unwrap()
}

async fn override_audit(f: &Fixture) -> Vec<String> {
    sqlx::query_scalar("SELECT reason FROM authz_audit WHERE resource = 'channel_instance:inst:oidc_override' ORDER BY id")
        .fetch_all(&f.pool)
        .await
        .unwrap()
}

/// Memberships whose source is an override issuer go when the override is changed, cleared, deleted or re-sent without
/// `groups: true`; the install issuer's and local memberships are never touched; a refused request purges nothing.
#[tokio::test]
async fn a_changed_cleared_or_groups_off_override_purges_the_old_issuers_memberships() {
    let f = fixture().await;
    let mut a = override_for(ISS_A);
    a["groups"] = json!(true);
    assert_eq!(f.put(&f.roles, "inst", Some(a.clone())).await.0, 201);
    seed_memberships(&f).await;
    let local = "local".to_string();
    let (src_a, src_b, src_i) = (
        format!("oidc:{ISS_A}"),
        format!("oidc:{ISS_B}"),
        format!("oidc:{INSTALL}"),
    );
    assert_eq!(sources(&f).await.len(), 4);

    // Re-sending the same override with groups: true purges nothing; a plain admin is refused and purges nothing.
    assert_eq!(f.put(&f.roles, "inst", Some(a.clone())).await.0, 200);
    assert_eq!(
        f.put(&f.plain, "inst", Some(override_for(ISS_B))).await.0,
        403
    );
    assert_eq!(sources(&f).await.len(), 4);

    // Changing the issuer purges the old issuer's rows only.
    let mut b = override_for(ISS_B);
    b["groups"] = json!(true);
    assert_eq!(f.put(&f.roles, "inst", Some(b.clone())).await.0, 200);
    let left = sources(&f).await;
    assert!(!left.contains(&src_a), "{left:?}");
    for kept in [&local, &src_b, &src_i] {
        assert!(left.contains(kept), "{kept} survives: {left:?}");
    }

    // Re-sending with groups false purges the current issuer's rows (default false).
    assert_eq!(
        f.put(&f.roles, "inst", Some(override_for(ISS_B))).await.0,
        200
    );
    let left = sources(&f).await;
    assert!(!left.contains(&src_b), "{left:?}");
    assert!(left.contains(&src_i) && left.contains(&local), "{left:?}");

    // Clearing purges what the cleared issuer still had.
    kubeclaw_store::identity::reconcile_groups(
        &f.pool,
        PrincipalId(
            sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'member'"#)
                .fetch_one(&f.pool)
                .await
                .unwrap(),
        ),
        ISS_B,
        &["gb".to_string()],
    )
    .await
    .unwrap();
    assert_eq!(f.put(&f.roles, "inst", None).await.0, 200);
    assert!(!sources(&f).await.contains(&src_b));

    let audit = override_audit(&f).await;
    assert_eq!(
        audit,
        vec![
            "oidc override set: groups=true, purged 0 group memberships".to_string(),
            "oidc override set: groups=true, purged 1 group memberships".to_string(),
            "oidc override set: groups=false, purged 1 group memberships".to_string(),
            "oidc override cleared: purged 1 group memberships".to_string(),
        ],
        "one row per change that moved the override or purged memberships; the unchanged re-send wrote none"
    );

    // Deleting an instance purges its override issuer's rows.
    let mut a2 = override_for(ISS_A);
    a2["groups"] = json!(true);
    assert_eq!(f.put(&f.roles, "inst", Some(a2)).await.0, 200);
    kubeclaw_store::identity::reconcile_groups(
        &f.pool,
        PrincipalId(
            sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'member'"#)
                .fetch_one(&f.pool)
                .await
                .unwrap(),
        ),
        ISS_A,
        &["ga".to_string()],
    )
    .await
    .unwrap();
    assert_eq!(f.delete(&f.roles, "inst").await.0, 204);
    let left = sources(&f).await;
    assert!(!left.contains(&src_a), "{left:?}");
    assert!(left.contains(&src_i) && left.contains(&local), "{left:?}");
}

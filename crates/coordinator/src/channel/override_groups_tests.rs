//! Group claims of a token verified through a channel instance's own `oidc` override: dropped before registration admission,
//! provisioning and reconciliation unless the override says `groups: true`. Real signed tokens against a JWKS server, through
//! `verify_and_resolve_oidc_principal`.

use super::{prepare_admit_tests, verify_and_resolve_oidc_principal, OVERRIDE_GROUPS_DROPPED};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
use rsa::traits::PublicKeyParts;
use serde_json::{json, Value};
use sqlx::PgPool;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const INSTALL: &str = "https://install.example";
const OFF: &str = "https://off.example";
const ON: &str = "https://on.example";
const AUD: &str = "tenant";
const ADMIN_GROUP: &str = "admins";

struct World {
    pool: PgPool,
    deps: crate::turn::TurnDeps,
    private: rsa::RsaPrivateKey,
    _server: MockServer,
    _guard: kubeclaw_test_support::Guard,
}

fn token(w: &World, issuer: &str, subject: &str, groups: &[&str]) -> Vec<u8> {
    let pem = w.private.to_pkcs1_pem(LineEnding::LF).unwrap();
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("kid-a".into());
    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    let claims = json!({"iss": issuer, "sub": subject, "aud": AUD, "exp": exp, "groups": groups});
    jsonwebtoken::encode(
        &header,
        &claims,
        &EncodingKey::from_rsa_pem(pem.as_bytes()).unwrap(),
    )
    .unwrap()
    .into_bytes()
}

async fn seed_instance(pool: &PgPool, id: &str, oidc: Option<Value>) {
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, oidc) VALUES ($1, 'web', '{}'::jsonb, $2)",
    )
    .bind(id)
    .bind(oidc)
    .execute(pool)
    .await
    .unwrap();
}

/// Instances `plain` (install verifier), `off` (override, groups unset), `on` (override, `groups: true`), and an administrator role
/// bound to the group `admins`.
async fn world() -> World {
    let (pool, guard) = kubeclaw_test_support::fresh_db().await;
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ('web', $1, 'brokered', 'oidc_jwt', '{}'::jsonb)",
    )
    .bind(format!("ghcr.io/x/web@sha256:{}", "0".repeat(64)))
    .execute(&pool)
    .await
    .unwrap();
    let private = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
    let public = private.to_public_key();
    let jwk = json!({
        "kty": "RSA", "use": "sig", "alg": "RS256", "kid": "kid-a",
        "n": URL_SAFE_NO_PAD.encode(public.n().to_bytes_be()),
        "e": URL_SAFE_NO_PAD.encode(public.e().to_bytes_be()),
    });
    let server = MockServer::start().await;
    // A path of its own: verifiers are cached process-wide by URL, and a reused port must not reach another test's cached keys.
    let jwks_path = format!("/jwks-{}.json", uuid::Uuid::new_v4());
    Mock::given(method("GET"))
        .and(path(jwks_path.clone()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "keys": [jwk] })))
        .mount(&server)
        .await;
    let jwks = format!("{}{jwks_path}", server.uri());
    let ov = |issuer: &str, groups: Option<bool>| {
        let mut v = json!({"issuer": issuer, "audience": AUD, "jwks_url": jwks});
        if let Some(g) = groups {
            v["groups"] = json!(g);
        }
        v
    };
    seed_instance(&pool, "plain", None).await;
    seed_instance(&pool, "off", Some(ov(OFF, None))).await;
    seed_instance(&pool, "on", Some(ov(ON, Some(true)))).await;

    let role: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO role (id, name) VALUES (gen_random_uuid(), 'superadmin') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'admin', 'admin:roles')",
    )
    .bind(role)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'group', $2)",
    )
    .bind(role)
    .bind(ADMIN_GROUP)
    .execute(&pool)
    .await
    .unwrap();

    let mut deps = prepare_admit_tests::deps(&pool);
    deps.oidc = Some(std::sync::Arc::new(crate::auth::OidcVerifier::new(
        INSTALL.into(),
        AUD.into(),
        jwks,
    )));
    World {
        pool,
        deps,
        private,
        _server: server,
        _guard: guard,
    }
}

async fn set_registration(pool: &PgPool, groups: &[&str]) {
    kubeclaw_store::registration_policy::put(
        pool,
        &kubeclaw_store::registration_policy::RegistrationPolicy {
            mode: kubeclaw_store::registration_policy::RegistrationMode::Open,
            allowed_groups: groups.iter().map(|s| s.to_string()).collect(),
            allowed_email_domains: vec![],
            pending_max: 1000,
        },
        uuid::Uuid::new_v4(),
    )
    .await
    .unwrap();
}

async fn memberships(pool: &PgPool, issuer: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        r#"SELECT g.name, gm.source FROM group_member gm JOIN "group" g ON g.id = gm.group_id
           JOIN identity i ON i.user_id = gm.user_id WHERE i.provider = $1 ORDER BY g.name"#,
    )
    .bind(format!("oidc:{issuer}"))
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn users_of(pool: &PgPool, issuer: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM identity WHERE provider = $1")
        .bind(format!("oidc:{issuer}"))
        .fetch_one(pool)
        .await
        .unwrap()
}

/// With groups off, a token whose group name matches an administrator group is neither admitted by a group-gated registration policy,
/// nor provisioned, nor made a member; under open registration it is admitted on its own merits and still joins nothing.
#[tokio::test]
async fn an_override_without_groups_never_lets_a_group_claim_admit_provision_or_join() {
    let w = world().await;
    let dropped_before = OVERRIDE_GROUPS_DROPPED.get();

    set_registration(&w.pool, &[ADMIN_GROUP]).await;
    let refused = verify_and_resolve_oidc_principal(
        &w.deps,
        "off",
        &token(&w, OFF, "mallory", &[ADMIN_GROUP]),
    )
    .await;
    assert!(
        refused.is_err(),
        "the gate reads the dropped claim: {refused:?}"
    );
    assert_eq!(
        users_of(&w.pool, OFF).await,
        0,
        "no user is provisioned from a dropped group claim"
    );
    assert!(memberships(&w.pool, OFF).await.is_empty());
    assert!(
        OVERRIDE_GROUPS_DROPPED.get() > dropped_before,
        "the drop is counted"
    );

    // Positive control: the same gate admits the same claim when the override opts in.
    let admitted =
        verify_and_resolve_oidc_principal(&w.deps, "on", &token(&w, ON, "carol", &[ADMIN_GROUP]))
            .await;
    assert!(admitted.is_ok(), "{admitted:?}");

    // Open registration with no gate: admitted for its own sake, but the claim reconciles nothing.
    set_registration(&w.pool, &[]).await;
    let ok = verify_and_resolve_oidc_principal(
        &w.deps,
        "off",
        &token(&w, OFF, "mallory", &[ADMIN_GROUP]),
    )
    .await;
    assert!(ok.is_ok(), "{ok:?}");
    assert_eq!(users_of(&w.pool, OFF).await, 1);
    assert!(
        memberships(&w.pool, OFF).await.is_empty(),
        "the claimed administrator group is not joined"
    );
    let in_group: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM group_member gm JOIN "group" g ON g.id = gm.group_id WHERE g.name = $1 AND gm.source = $2"#)
        .bind(ADMIN_GROUP)
        .bind(format!("oidc:{OFF}"))
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(in_group, 0);
}

/// `groups: true` set on the override: the claim is admitted, provisioned and reconciled as for the install verifier.
#[tokio::test]
async fn an_override_with_groups_true_reconciles_groups() {
    let w = world().await;
    set_registration(&w.pool, &[ADMIN_GROUP]).await;
    let dropped_before = OVERRIDE_GROUPS_DROPPED.get();
    verify_and_resolve_oidc_principal(
        &w.deps,
        "on",
        &token(&w, ON, "carol", &[ADMIN_GROUP, "dev"]),
    )
    .await
    .expect("admitted");
    assert_eq!(
        memberships(&w.pool, ON).await,
        vec![
            (ADMIN_GROUP.to_string(), format!("oidc:{ON}")),
            ("dev".to_string(), format!("oidc:{ON}"))
        ]
    );
    assert_eq!(
        OVERRIDE_GROUPS_DROPPED.get(),
        dropped_before,
        "nothing was dropped"
    );
}

/// The install-wide verifier keeps reconciling groups, and an override's purge never reaches its memberships.
#[tokio::test]
async fn install_issuer_tokens_are_unchanged() {
    let w = world().await;
    set_registration(&w.pool, &[ADMIN_GROUP]).await;
    verify_and_resolve_oidc_principal(
        &w.deps,
        "plain",
        &token(&w, INSTALL, "alice", &[ADMIN_GROUP]),
    )
    .await
    .expect("admitted");
    assert_eq!(
        memberships(&w.pool, INSTALL).await,
        vec![(ADMIN_GROUP.to_string(), format!("oidc:{INSTALL}"))]
    );
}

//! G6a registration (docs/specs/2026-10-07-v2-workload-identity.md §4-§6, §9): the admin put route for a capability
//! that declares `workload`, and (Task 4) the service-token mint/rotate routes and CLI for it. A real admin REST server
//! over a real Postgres; no gateway here (the exchange has its own suite).
mod common;

use common::{
    grant_role, http_login, spawn_admin_server, spawn_admin_server_with,
    spawn_admin_server_with_policy,
};
use kubeclaw_broker::{Catalog, CatalogEntry, CredentialPosition, Destination, KeyRing};
use kubeclaw_policy::{AuthzRequest, Decision, PermissionSet, PolicyEngine, SqlPolicyEngine};
use kubeclaw_store::registry::{put_capability, CapabilityManifest, Uses, WorkloadDecl};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;

struct Env {
    addr: std::net::SocketAddr,
    token: String,
    pool: PgPool,
    client: reqwest::Client,
    _g: kubeclaw_test_support::Guard,
}

const ADMIN_PW: &str = "admin password 123";

async fn env_with(
    spawn: impl std::future::Future<
        Output = (std::net::SocketAddr, PgPool, kubeclaw_test_support::Guard),
    >,
) -> Env {
    let (addr, pool, g) = spawn.await;
    let hash = kubeclaw_store::rbac::hash_password(ADMIN_PW).unwrap();
    let id: uuid::Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ('admin', 'active', $1) RETURNING id"#,
    )
    .bind(&hash)
    .fetch_one(&pool)
    .await
    .unwrap();
    grant_role(&pool, "user", &id.to_string(), "admin", "admin:*").await;
    let token = http_login(addr, "admin", ADMIN_PW).await;
    Env {
        addr,
        token,
        pool,
        client: reqwest::Client::new(),
        _g: g,
    }
}

async fn env() -> Env {
    env_with(async {
        let (pool, g) = kubeclaw_test_support::fresh_db().await;
        (spawn_admin_server(pool.clone()).await, pool, g)
    })
    .await
}

fn manifest(name: &str, endpoint: &str, workload: Option<(&str, &str)>) -> Value {
    let mut m = json!({
        "name": name,
        "image": format!("registry.example/{name}@sha256:{}", "0".repeat(64)),
        "endpoint": endpoint,
        "credentials": [], "hooks": [],
    });
    if let Some((namespace, service_account)) = workload {
        m["workload"] = json!({"namespace": namespace, "service_account": service_account});
    }
    m
}

/// Capability names are `[a-z0-9_]` but a DNS-1123 label / ServiceAccount name cannot hold `_`, so the host label and
/// the ServiceAccount use the dashed form of the capability name.
fn ext(name: &str) -> Value {
    let dns = name.replace('_', "-");
    // https: these tests pin workload warnings, not the #136 plain-http endpoint warning.
    manifest(
        name,
        &format!("https://{dns}.acme-docs.svc.cluster.local:8080/mcp"),
        Some(("acme-docs", dns.as_str())),
    )
}

impl Env {
    async fn put(&self, name: &str, body: &Value) -> (u16, String) {
        let r = self
            .client
            .put(format!(
                "http://{}/admin/registry/capabilities/{name}",
                self.addr
            ))
            .bearer_auth(&self.token)
            .json(body)
            .send()
            .await
            .unwrap();
        flat_put(r.status().as_u16(), r.text().await.unwrap_or_default())
    }
    async fn get(&self, name: &str) -> (u16, String) {
        let r = self
            .client
            .get(format!(
                "http://{}/admin/registry/capabilities/{name}",
                self.addr
            ))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap();
        flat(r.status().as_u16(), r.text().await.unwrap_or_default())
    }
    async fn epoch(&self, name: &str) -> Option<i32> {
        sqlx::query_scalar(r#"SELECT token_epoch FROM "user" WHERE username = $1"#)
            .bind(format!("svc:{name}"))
            .fetch_optional(&self.pool)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn a_workload_put_creates_the_principal_and_default_buckets_and_is_idempotent() {
    let e = env().await;
    let (s, text) = e.put("docs_index", &ext("docs_index")).await;
    assert_eq!(
        (s, text.as_str()),
        (201, ""),
        "created, no warnings, empty body"
    );
    let status: String = sqlx::query_scalar(
        r#"SELECT status FROM "user" WHERE username = 'svc:docs_index' AND kind = 'service'"#,
    )
    .fetch_one(&e.pool)
    .await
    .unwrap();
    assert_eq!(status, "active");
    let kinds: Vec<String> = sqlx::query_scalar(
        r#"SELECT kind FROM quota_bucket WHERE principal = (SELECT id FROM "user" WHERE username = 'svc:docs_index') ORDER BY kind"#,
    )
    .fetch_all(&e.pool)
    .await
    .unwrap();
    assert_eq!(
        kinds,
        ["embedding_call", "llm_call", "tool_invocation"],
        "no bucket = unmetered, so the put creates them"
    );
    // An identical re-put: 200, nothing changes (the epoch is stable, no extra bucket rows).
    let (s, text) = e.put("docs_index", &ext("docs_index")).await;
    assert_eq!((s, text.as_str()), (200, ""));
    assert_eq!(e.epoch("docs_index").await, Some(0));
    // GET round-trips the declaration (what `kubeclaw-admin registry get capability` prints).
    let (s, text) = e.get("docs_index").await;
    assert_eq!(s, 200);
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["workload"],
        json!({"namespace": "acme-docs", "service_account": "docs-index"})
    );
    // Control: a legacy capability gets NO principal and no workload key.
    let (s, _) = e
        .put(
            "legacy",
            &manifest("legacy", "http://legacy:8080/mcp", None),
        )
        .await;
    assert_eq!(s, 201);
    assert_eq!(e.epoch("legacy").await, None);
    assert!(serde_json::from_str::<Value>(&e.get("legacy").await.1)
        .unwrap()
        .get("workload")
        .is_none());
}

#[tokio::test]
async fn bad_endpoints_are_400_with_the_documented_messages_and_nothing_is_stored() {
    let e = env().await;
    for (endpoint, ns, want) in [
        (
            "http://x.other.svc.cluster.local/mcp",
            "acme-docs",
            "endpoint host must be exactly <service>.acme-docs.svc.cluster.local",
        ),
        (
            "http://x.acme-docs.svc/mcp",
            "acme-docs",
            "endpoint host must be exactly",
        ),
        ("http://x/mcp", "acme-docs", "endpoint host must be exactly"),
        (
            "http://x.acme-docs.svc.cluster.local.attacker.example/mcp",
            "acme-docs",
            "endpoint host must be exactly",
        ),
        (
            "http://x.acme-docs.svc.cluster.local%2eattacker.example/mcp",
            "acme-docs",
            "endpoint host must be exactly",
        ),
        (
            "http://a.x.acme-docs.svc.cluster.local/mcp",
            "acme-docs",
            "endpoint host must be exactly",
        ),
        (
            "http://acme-docs.svc.cluster.local/mcp",
            "acme-docs",
            "endpoint host must be exactly",
        ),
        (
            "http://u:p@x.acme-docs.svc.cluster.local/mcp",
            "acme-docs",
            "endpoint must not contain userinfo",
        ),
        (
            "http://10.0.0.5:8080/mcp",
            "acme-docs",
            "endpoint host must be the service's DNS name, not an IP address",
        ),
        (
            "http://[::1]:8080/mcp",
            "acme-docs",
            "endpoint host must be the service's DNS name, not an IP address",
        ),
        (
            "ftp://x.acme-docs.svc.cluster.local/mcp",
            "acme-docs",
            "endpoint scheme must be http or https",
        ),
        // The schema's `format: uri` MAY already refuse this (jsonschema validates formats per draft), so only the
        // status is asserted; the `endpoint is not a valid URL` text is pinned by the `endpoint_errors` unit test.
        ("not a url", "acme-docs", ""),
    ] {
        let (s, text) = e
            .put("probe", &manifest("probe", endpoint, Some((ns, "probe"))))
            .await;
        assert_eq!(s, 400, "{endpoint}: {text}");
        assert!(text.contains(want), "{endpoint}: want {want:?} in {text:?}");
        assert_eq!(
            e.get("probe").await.0,
            404,
            "{endpoint}: a refused put stores nothing"
        );
        assert_eq!(
            e.epoch("probe").await,
            None,
            "{endpoint}: and creates no principal"
        );
    }
    // Positive controls: the exact FQDN with and without a port or a path, https, and an uppercase host (the URL
    // parser lower-cases it) are all accepted.
    for (i, endpoint) in [
        "http://probe.acme-docs.svc.cluster.local:8080/mcp",
        "https://probe.acme-docs.svc.cluster.local/mcp",
        "http://probe.acme-docs.svc.cluster.local",
        "http://PROBE.ACME-DOCS.SVC.CLUSTER.LOCAL/x?y=1",
    ]
    .iter()
    .enumerate()
    {
        let (s, text) = e
            .put(
                "probe",
                &manifest("probe", endpoint, Some(("acme-docs", "probe"))),
            )
            .await;
        assert_eq!(s, if i == 0 { 201 } else { 200 }, "{endpoint}: {text}");
    }
}

#[tokio::test]
async fn the_scheme_rule_applies_to_every_put_but_a_legacy_host_is_never_restricted() {
    let e = env().await;
    // SD5: scheme http/https for EVERY put; the host rule and the userinfo ban only for a workload manifest.
    let (s, text) = e
        .put("legacy", &manifest("legacy", "ftp://legacy:21/mcp", None))
        .await;
    assert_eq!(s, 400);
    assert!(
        text.contains("endpoint scheme must be http or https"),
        "{text}"
    );
    for endpoint in [
        "http://capability-echo:8080/mcp",
        "http://anywhere.example:9/mcp",
        "http://u:p@legacy/mcp",
        "http://10.1.2.3/mcp",
    ] {
        let (s, text) = e.put("legacy", &manifest("legacy", endpoint, None)).await;
        assert!(s == 201 || s == 200, "{endpoint}: {s} {text}");
    }
    // Put-only validation (R216): a stored legacy row with an arbitrary endpoint still loads and lists.
    sqlx::query(
        "UPDATE capability_manifest SET endpoint = 'gopher://old-style' WHERE name = 'legacy'",
    )
    .execute(&e.pool)
    .await
    .unwrap();
    let (s, text) = e.get("legacy").await;
    assert_eq!(s, 200, "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["endpoint"],
        "gopher://old-style"
    );
    assert!(
        kubeclaw_store::capability::load_all_capability_manifests(&e.pool)
            .await
            .unwrap()
            .iter()
            .any(|c| c.name == "legacy")
    );
}

#[tokio::test]
async fn the_kubeclaw_namespace_is_refused_for_a_workload_and_any_other_is_accepted() {
    let e = env().await; // AdminState's default coordinator namespace is "kubeclaw"
    let own = manifest(
        "own",
        "http://own.kubeclaw.svc.cluster.local/mcp",
        Some(("kubeclaw", "own")),
    );
    let (s, text) = e.put("own", &own).await;
    assert_eq!(s, 400);
    assert_eq!(
        text,
        "workload.namespace must not be the kubeclaw namespace \"kubeclaw\"; a capability that runs there uses the legacy manual service-token path"
    );
    assert_eq!(e.get("own").await.0, 404);
    let (s, _) = e
        .put(
            "own",
            &manifest(
                "own",
                "http://own.other.svc.cluster.local/mcp",
                Some(("other", "own")),
            ),
        )
        .await;
    assert_eq!(
        s, 201,
        "positive control: the identical manifest in another namespace"
    );
}

#[tokio::test]
async fn a_duplicate_pair_is_409_and_the_first_capability_is_untouched() {
    let e = env().await;
    assert_eq!(
        e.put(
            "first",
            &manifest(
                "first",
                "http://first.acme.svc.cluster.local/mcp",
                Some(("acme", "shared"))
            )
        )
        .await
        .0,
        201
    );
    let before = e.get("first").await.1;
    let (s, text) = e
        .put(
            "second",
            &manifest(
                "second",
                "http://second.acme.svc.cluster.local/mcp",
                Some(("acme", "shared")),
            ),
        )
        .await;
    assert_eq!(s, 409);
    assert_eq!(
        text,
        "workload (namespace, service_account) is already declared by another capability; use a dedicated ServiceAccount per capability"
    );
    assert_eq!(e.get("second").await.0, 404);
    assert_eq!(e.epoch("second").await, None);
    assert_eq!(e.get("first").await.1, before);
    // Positive control: a different ServiceAccount in the same namespace is fine.
    assert_eq!(
        e.put(
            "second",
            &manifest(
                "second",
                "http://second.acme.svc.cluster.local/mcp",
                Some(("acme", "mine"))
            )
        )
        .await
        .0,
        201
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sixteen_concurrent_puts_of_one_pair_over_http_yield_one_201_and_fifteen_409() {
    let e = std::sync::Arc::new(env().await);
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(16));
    let mut handles = Vec::new();
    for i in 0..16 {
        let (e, barrier) = (e.clone(), barrier.clone());
        handles.push(tokio::spawn(async move {
            let name = format!("racer_{i}");
            let m = manifest(
                &name,
                &format!("http://racer-{i}.acme.svc.cluster.local/mcp"),
                Some(("acme", "contended")),
            );
            barrier.wait().await;
            e.put(&name, &m).await.0
        }));
    }
    let mut statuses = Vec::new();
    for h in handles {
        statuses.push(h.await.unwrap());
    }
    assert_eq!(
        statuses.iter().filter(|s| **s == 201).count(),
        1,
        "{statuses:?}"
    );
    assert_eq!(
        statuses.iter().filter(|s| **s == 409).count(),
        15,
        "{statuses:?}"
    );
}

#[tokio::test]
async fn a_disabled_principal_stays_disabled_and_the_put_says_so_until_it_is_enabled() {
    let e = env().await;
    let warning = "service principal svc:docs_index is disabled; run `kubeclaw-admin user enable svc:docs_index` before the capability can exchange";
    assert_eq!(
        e.put("docs_index", &ext("docs_index")).await,
        (201, String::new())
    );
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE username = 'svc:docs_index'"#)
        .execute(&e.pool)
        .await
        .unwrap();
    let (s, text) = e.put("docs_index", &ext("docs_index")).await;
    assert_eq!(s, 200);
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["warnings"],
        json!([warning])
    );
    let status: String =
        sqlx::query_scalar(r#"SELECT status FROM "user" WHERE username = 'svc:docs_index'"#)
            .fetch_one(&e.pool)
            .await
            .unwrap();
    assert_eq!(
        status, "disabled",
        "a put never re-enables a principal (SD8)"
    );
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE username = 'svc:docs_index'"#)
        .execute(&e.pool)
        .await
        .unwrap();
    assert_eq!(
        e.put("docs_index", &ext("docs_index")).await,
        (200, String::new()),
        "positive control: enabled -> no warning"
    );
}

#[test]
fn workload_name_helpers_agree_with_the_schema() {
    // The schema pattern, the migration CHECK and the Rust helpers are three copies of one rule: keep them equal.
    let (n63, n64, s253, s254) = (
        "a".repeat(63),
        "a".repeat(64),
        "a".repeat(253),
        "a".repeat(254),
    );
    let names = [
        "a",
        "0",
        "a-b",
        "9ns",
        "a.b",
        "a-b.c",
        "0.1",
        "",
        "A",
        "-a",
        "a-",
        ".a",
        "a.",
        "a..b",
        "a_b",
        "a:b",
        "a/b",
        "a b",
        "ns\n",
        "é",
        "a.-b",
        "a-.b",
        n63.as_str(),
        n64.as_str(),
        s253.as_str(),
        s254.as_str(),
    ];
    let schema_ok = |ns: &str, sa: &str| {
        let mut m = manifest("c", "http://c:8080/mcp", None);
        m["hooks"] = json!(["kubeclaw/on_turn_pre"]);
        m["workload"] = json!({"namespace": ns, "service_account": sa});
        kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::ManifestCapability, &m).is_ok()
    };
    for n in names {
        assert_eq!(
            schema_ok(n, "sa"),
            kubeclaw_store::registry::valid_workload_namespace(n),
            "namespace {n:?}"
        );
        assert_eq!(
            schema_ok("ns", n),
            kubeclaw_store::registry::valid_workload_service_account(n),
            "service_account {n:?}"
        );
    }
}

#[tokio::test]
async fn the_refused_namespace_follows_the_coordinators_own_namespace() {
    let e = env_with(async {
        let (pool, g) = kubeclaw_test_support::fresh_db().await;
        (
            common::spawn_admin_server_with_namespace(pool.clone(), "kubeclaw-e2e").await,
            pool,
            g,
        )
    })
    .await;
    let own = manifest(
        "own",
        "http://own.kubeclaw-e2e.svc.cluster.local/mcp",
        Some(("kubeclaw-e2e", "own")),
    );
    let (s, text) = e.put("own", &own).await;
    assert_eq!(s, 400);
    assert!(text.contains("\"kubeclaw-e2e\""), "{text}");
    // The default name is just another namespace here (positive control).
    let other = manifest(
        "own",
        "http://own.kubeclaw.svc.cluster.local/mcp",
        Some(("kubeclaw", "own")),
    );
    assert_eq!(e.put("own", &other).await.0, 201);
}

// ---------- Task 4: mint / rotate ----------

impl Env {
    async fn post(&self, path: &str) -> (u16, String) {
        let r = self
            .client
            .post(format!("http://{}{path}", self.addr))
            .bearer_auth(&self.token)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        flat(r.status().as_u16(), r.text().await.unwrap_or_default())
    }
}

const MINT_REFUSED: &str = "the capability declares workload identity; obtain the service token by exchange, or remove \"workload\" from the manifest to use manual tokens";

#[tokio::test]
async fn mint_is_refused_for_a_workload_capability_and_unchanged_for_a_legacy_one() {
    let e = env().await;
    e.put("docs_index", &ext("docs_index")).await;
    e.put(
        "legacy",
        &manifest("legacy", "http://legacy:8080/mcp", None),
    )
    .await;
    let (s, text) = e
        .post("/admin/registry/capabilities/docs_index/service-token")
        .await;
    assert_eq!((s, text.as_str()), (409, MINT_REFUSED));
    assert_eq!(
        e.epoch("docs_index").await,
        Some(0),
        "a refused mint changes nothing"
    );
    // Positive control: the legacy capability mints a token as before.
    let (s, text) = e
        .post("/admin/registry/capabilities/legacy/service-token")
        .await;
    assert_eq!(s, 200, "{text}");
    assert!(serde_json::from_str::<Value>(&text).unwrap()["token"]
        .as_str()
        .is_some_and(|t| t.matches('.').count() == 2));
    // Removing `workload` re-enables manual mint (and bumps the epoch, SD6).
    assert_eq!(
        e.put(
            "docs_index",
            &manifest("docs_index", "http://docs-index:8080/mcp", None)
        )
        .await
        .0,
        200
    );
    assert_eq!(e.epoch("docs_index").await, Some(1));
    assert_eq!(
        e.post("/admin/registry/capabilities/docs_index/service-token")
            .await
            .0,
        200
    );
    // An unknown capability is still a 404 (not a 409).
    assert_eq!(
        e.post("/admin/registry/capabilities/nobody/service-token")
            .await
            .0,
        404
    );
}

#[tokio::test]
async fn rotate_bumps_the_epoch_and_returns_no_token_for_a_workload_capability() {
    let e = env().await;
    e.put("docs_index", &ext("docs_index")).await;
    e.put(
        "legacy",
        &manifest("legacy", "http://legacy:8080/mcp", None),
    )
    .await;
    let (s, text) = e
        .post("/admin/registry/capabilities/docs_index/service-token/rotate")
        .await;
    assert_eq!(s, 200, "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap(),
        json!({"rotated": true, "epoch": 1})
    );
    assert_eq!(e.epoch("docs_index").await, Some(1));
    let (_, text) = e
        .post("/admin/registry/capabilities/docs_index/service-token/rotate")
        .await;
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap(),
        json!({"rotated": true, "epoch": 2}),
        "each rotate bumps once"
    );
    // Legacy: the first mint creates the principal, rotate then returns a token and ONLY a token.
    e.post("/admin/registry/capabilities/legacy/service-token")
        .await;
    let (s, text) = e
        .post("/admin/registry/capabilities/legacy/service-token/rotate")
        .await;
    assert_eq!(s, 200);
    let body: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        body.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["token"],
        "the legacy body is unchanged"
    );
    assert_eq!(e.epoch("legacy").await, Some(1));
}

#[tokio::test]
async fn adding_workload_revokes_a_manually_minted_token_and_changing_the_pair_bumps_again() {
    let e = env().await;
    e.put(
        "rag",
        &manifest("rag", "http://rag.acme.svc.cluster.local/mcp", None),
    )
    .await;
    let (s, _) = e
        .post("/admin/registry/capabilities/rag/service-token")
        .await;
    assert_eq!(s, 200);
    assert_eq!(e.epoch("rag").await, Some(0));
    let with = |sa: &str| {
        manifest(
            "rag",
            "http://rag.acme.svc.cluster.local/mcp",
            Some(("acme", sa)),
        )
    };
    e.put("rag", &with("rag")).await;
    assert_eq!(
        e.epoch("rag").await,
        Some(1),
        "absent -> set revokes the manual token (clarification (d))"
    );
    e.put("rag", &with("rag")).await;
    assert_eq!(
        e.epoch("rag").await,
        Some(1),
        "an identical re-put does not"
    );
    e.put("rag", &with("rag2")).await;
    assert_eq!(e.epoch("rag").await, Some(2), "a changed pair does");
}

// Multi-thread flavor is REQUIRED: `common::run_cli` blocks the test thread while the admin server runs on the same
// runtime; on the default current-thread runtime the CLI times out (as `admin_cli.rs` does for its CLI tests).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cli_prints_the_rotate_notice_without_a_credential_file_and_surfaces_the_mint_conflict()
{
    let e = env().await;
    e.put("docs_index", &ext("docs_index")).await;
    let url = format!("http://{}", e.addr);
    let out = std::env::temp_dir().join(format!("kubeclaw-wi-cred-{}", std::process::id()));
    let _ = std::fs::remove_file(&out);
    let rotate = common::run_cli(
        &[
            "--url",
            &url,
            "capability",
            "service-token",
            "rotate",
            "docs_index",
            "--token",
            &e.token,
            "--credential-out",
            out.to_str().unwrap(),
        ],
        None,
    );
    assert!(rotate.status_ok, "{}", rotate.stderr);
    assert_eq!(
        rotate.stdout,
        "rotated svc:docs_index to epoch 1; the workload re-exchanges for a fresh token"
    );
    assert!(
        !out.exists(),
        "no credential file is written for a workload capability"
    );
    let mint = common::run_cli(
        &[
            "--url",
            &url,
            "capability",
            "service-token",
            "mint",
            "docs_index",
            "--token",
            &e.token,
        ],
        None,
    );
    assert!(!mint.status_ok, "mint must exit non-zero");
    assert!(
        mint.stderr.contains("conflict: ") && mint.stderr.contains(MINT_REFUSED),
        "{}",
        mint.stderr
    );
}

#[tokio::test]
async fn a_workload_rotate_ignores_ttl_secs_and_a_legacy_rotate_still_validates_it() {
    let e = env().await;
    e.put("docs_index", &ext("docs_index")).await;
    e.put(
        "legacy",
        &manifest("legacy", "http://legacy:8080/mcp", None),
    )
    .await;
    e.post("/admin/registry/capabilities/legacy/service-token")
        .await;
    let rotate = |name: &'static str| {
        let e = &e;
        async move {
            let r = e
                .client
                .post(format!(
                    "http://{}/admin/registry/capabilities/{name}/service-token/rotate",
                    e.addr
                ))
                .bearer_auth(&e.token)
                .json(&json!({"ttl_secs": 0}))
                .send()
                .await
                .unwrap();
            r.status().as_u16()
        }
    };
    assert_eq!(
        rotate("docs_index").await,
        200,
        "a workload rotate mints nothing, so ttl is moot"
    );
    assert_eq!(
        rotate("legacy").await,
        400,
        "positive control: the legacy path still validates ttl"
    );
}

// ---------- G6b: the credentials cap and the ungranted-credential warning ----------

fn host_entry(id: &str) -> CatalogEntry {
    CatalogEntry {
        websocket: false,
        id: id.to_string(),
        destination: Destination::Host {
            host: "api.example.com".into(),
            port: 443,
        },
        scheme: Default::default(),
        position: CredentialPosition::Header,
        base_url_envs: Default::default(),
        credential_ref: None,
    }
}

fn catalog_of(ids: &[String]) -> Catalog {
    Catalog {
        entries: ids.iter().map(|i| host_entry(i)).collect(),
    }
}

async fn env_with_catalog(ids: Vec<String>) -> Env {
    env_with(async move {
        let (pool, g) = kubeclaw_test_support::fresh_db().await;
        let addr =
            spawn_admin_server_with(pool.clone(), catalog_of(&ids), KeyRing::generate("k1")).await;
        (addr, pool, g)
    })
    .await
}

fn ids_named(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("c{i:02}")).collect()
}

fn warn(cap: &str, id: &str) -> String {
    format!("credential {id:?} is declared but svc:{cap} holds no credential:{id} grant; the capability gets no broker token for it until an operator binds a role granting it")
}

fn warnings(body: &str) -> Vec<String> {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["warnings"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|w| w.as_str().map(str::to_string))
        .collect()
}

async fn svc_id(e: &Env, cap: &str) -> uuid::Uuid {
    sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = $1"#)
        .bind(format!("svc:{cap}"))
        .fetch_one(&e.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn sixteen_credentials_are_accepted_and_seventeen_are_a_400_naming_the_bound() {
    let all = ids_named(17);
    let e = env_with_catalog(all.clone()).await;
    let mut m = ext("docs_index");
    m["credentials"] = json!(&all[..16]);
    let (s, _) = e.put("docs_index", &m).await;
    assert_eq!(s, 201, "positive control: exactly 16 is accepted");
    m["credentials"] = json!(&all);
    let (s, text) = e.put("docs_index", &m).await;
    assert_eq!(s, 400, "{text}");
    // The message names the bound; `field` (not flattened here) names the input.
    assert!(text.contains("16"), "the message names the bound: {text}");
    let r = e
        .client
        .put(format!(
            "http://{}/admin/registry/capabilities/docs_index",
            e.addr
        ))
        .bearer_auth(&e.token)
        .json(&m)
        .send()
        .await
        .unwrap();
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["field"], "credentials", "{v}");
    let (_, got) = e.get("docs_index").await;
    let stored: Value = serde_json::from_str(&got).unwrap();
    assert_eq!(
        stored["credentials"].as_array().unwrap().len(),
        16,
        "the refused put stored nothing"
    );
    // The cap applies to a legacy (no workload) capability too.
    let mut legacy = manifest("legacy_cap", "http://legacy-cap:8080/mcp", None);
    legacy["credentials"] = json!(&all);
    assert_eq!(e.put("legacy_cap", &legacy).await.0, 400);
    legacy["credentials"] = json!(&all[..16]);
    assert_eq!(
        e.put("legacy_cap", &legacy).await.0,
        201,
        "positive control"
    );
}

#[tokio::test]
async fn a_stored_over_cap_manifest_loads_but_must_be_trimmed_on_re_put() {
    let all = ids_named(17);
    let e = env_with_catalog(all.clone()).await;
    // A stored manifest is never re-validated (R216): write 17 ids straight through the store.
    put_capability(
        &e.pool,
        &CapabilityManifest {
            upstream: None,
            tools: None,
            approval_tools: Vec::new(),
            parallel_tools: Vec::new(),
            name: "docs_index".into(),
            image: format!("registry.example/docs_index@sha256:{}", "0".repeat(64)),
            endpoint: "http://docs-index.acme-docs.svc.cluster.local:8080/mcp".into(),
            credentials: all.clone(),
            user_credentials: Vec::new(),
            hooks: vec![],
            hook_config: Default::default(),
            uses: Uses::default(),
            identity_claims: None,
            workload: Some(WorkloadDecl {
                namespace: "acme-docs".into(),
                service_account: "docs-index".into(),
            }),
        },
    )
    .await
    .unwrap();
    let (s, got) = e.get("docs_index").await;
    assert_eq!(s, 200, "the stored over-cap manifest still loads");
    assert_eq!(
        serde_json::from_str::<Value>(&got).unwrap()["credentials"]
            .as_array()
            .unwrap()
            .len(),
        17
    );
    let mut m = ext("docs_index");
    m["credentials"] = json!(&all);
    assert_eq!(
        e.put("docs_index", &m).await.0,
        400,
        "re-putting it unchanged is refused"
    );
    m["credentials"] = json!(&all[..16]);
    assert_eq!(
        e.put("docs_index", &m).await.0,
        200,
        "trimmed, it is accepted"
    );
}

#[tokio::test]
async fn a_workload_put_warns_for_each_declared_credential_the_principal_is_not_granted() {
    let e = env_with_catalog(ids_named(3)).await;
    let mut m = ext("docs_index");
    m["credentials"] = json!(["c01", "c00", "c00"]); // unsorted and duplicated
    let (s, text) = e.put("docs_index", &m).await;
    assert_eq!(s, 201, "the warning never changes the status: {text}");
    assert_eq!(
        warnings(&text),
        vec![warn("docs_index", "c00"), warn("docs_index", "c01")]
    );
    let svc = svc_id(&e, "docs_index").await.to_string();
    grant_role(&e.pool, "user", &svc, "invoke", "credential:c00").await;
    let (s, text) = e.put("docs_index", &m).await;
    assert_eq!(s, 200);
    assert_eq!(
        warnings(&text),
        vec![warn("docs_index", "c01")],
        "granted ids drop out"
    );
    // A `read` grant on the other id does not count.
    grant_role(&e.pool, "user", &svc, "read", "credential:c01").await;
    assert_eq!(
        warnings(&e.put("docs_index", &m).await.1),
        vec![warn("docs_index", "c01")]
    );
    // The wildcard grant covers everything: an empty body, as before this cycle.
    grant_role(&e.pool, "user", &svc, "invoke", "credential:*").await;
    assert_eq!(e.put("docs_index", &m).await, (200, String::new()));
    // A legacy capability (no workload) has no exchange, hence no warning.
    let mut legacy = manifest("legacy_cap", "https://legacy-cap:8080/mcp", None);
    legacy["credentials"] = json!(["c00"]);
    assert_eq!(e.put("legacy_cap", &legacy).await, (201, String::new()));
    // The warning reads the grants without an audit row.
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource LIKE 'credential:%'")
            .fetch_one(&e.pool)
            .await
            .unwrap();
    assert_eq!(rows, 0);
}

/// Delegates `authorize` to the real engine (so the admin's own grant check passes) but fails `effective_grants`.
struct FailingEffectiveGrants {
    inner: SqlPolicyEngine,
    /// Off until the test has logged in: the login's session object (`POST /v1/session`) reads the effective grants too.
    armed: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait::async_trait]
impl PolicyEngine for FailingEffectiveGrants {
    async fn authorize(&self, req: &AuthzRequest) -> anyhow::Result<Decision> {
        self.inner.authorize(req).await
    }
    async fn effective_grants(&self, principal: PrincipalId) -> anyhow::Result<PermissionSet> {
        if !self.armed.load(std::sync::atomic::Ordering::SeqCst) {
            return self.inner.effective_grants(principal).await;
        }
        anyhow::bail!("simulated effective_grants failure")
    }
}

#[tokio::test]
async fn a_failure_to_read_the_grants_downgrades_to_no_warning_and_the_put_still_succeeds() {
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let armed_in = armed.clone();
    let e = env_with(async move {
        let (pool, g) = kubeclaw_test_support::fresh_db().await;
        let policy = Arc::new(FailingEffectiveGrants {
            inner: SqlPolicyEngine::new(pool.clone()),
            armed: armed_in,
        });
        let addr =
            spawn_admin_server_with_policy(pool.clone(), policy, catalog_of(&ids_named(1))).await;
        (addr, pool, g)
    })
    .await;
    armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut m = ext("docs_index");
    m["credentials"] = json!(["c00"]);
    assert_eq!(
        e.put("docs_index", &m).await,
        (201, String::new()),
        "stored, no warning, no failure"
    );
    let (_, got) = e.get("docs_index").await;
    assert_eq!(
        serde_json::from_str::<Value>(&got).unwrap()["credentials"],
        json!(["c00"])
    );
}

async fn actor(e: &Env, name: &str, grants: &[(&str, &str)]) -> String {
    let hash = kubeclaw_store::rbac::hash_password(ADMIN_PW).unwrap();
    let id: uuid::Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2) RETURNING id"#,
    )
    .bind(name)
    .bind(&hash)
    .fetch_one(&e.pool)
    .await
    .unwrap();
    for (verb, resource) in grants {
        grant_role(&e.pool, "user", &id.to_string(), verb, resource).await;
    }
    http_login(e.addr, name, ADMIN_PW).await
}

impl Env {
    async fn put_as(&self, token: &str, name: &str, body: &Value) -> (u16, String) {
        let r = self
            .client
            .put(format!(
                "http://{}/admin/registry/capabilities/{name}",
                self.addr
            ))
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .unwrap();
        flat_put(r.status().as_u16(), r.text().await.unwrap_or_default())
    }
    async fn put_role(&self, name: &str, permissions: Value) -> u16 {
        self.client
            .put(format!("http://{}/admin/roles/{name}", self.addr))
            .bearer_auth(&self.token)
            .json(&json!({ "permissions": permissions }))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }
    async fn bind_as(&self, token: &str, role: &str, subject: &str) -> (u16, String) {
        let r = self
            .client
            .post(format!("http://{}/admin/bindings", self.addr))
            .bearer_auth(token)
            .json(&json!({"role": role, "subject_kind": "user", "subject": subject}))
            .send()
            .await
            .unwrap();
        flat(r.status().as_u16(), r.text().await.unwrap_or_default())
    }
}

#[tokio::test]
async fn a_manifest_put_confers_nothing_and_only_an_actor_who_holds_the_grant_can_bind_it() {
    let e = env_with_catalog(ids_named(1)).await;
    // The registering actor can write manifests and roles but holds no `invoke credential:c00`.
    let reg = actor(
        &e,
        "registrar",
        &[("admin", "admin:capabilities"), ("admin", "admin:roles")],
    )
    .await;
    let mut m = ext("docs_index");
    m["credentials"] = json!(["c00"]);
    let (s, text) = e.put_as(&reg, "docs_index", &m).await;
    assert_eq!(s, 201, "{text}");
    assert_eq!(
        warnings(&text),
        vec![warn("docs_index", "c00")],
        "the put granted nothing"
    );
    assert_eq!(
        e.put_role(
            "cred-c00",
            json!([{"verb": "invoke", "resource": "credential:c00"}])
        )
        .await,
        201, // the role PUT answers 201 on create
        "the superuser defines the role"
    );
    assert_eq!(
        e.bind_as(&reg, "cred-c00", "svc:docs_index").await,
        (403, "actor does not hold invoke credential:c00".to_string()),
        "the dominance guard (the NotDominated body, not an empty admin-grant 403): the registrar cannot bind a grant it does not hold"
    );
    let (s, text) = e.put_as(&reg, "docs_index", &m).await;
    assert_eq!(
        (s, warnings(&text)),
        (200, vec![warn("docs_index", "c00")]),
        "still ungranted after the refused binding"
    );
    // The superuser holds the grant (it dominates everything), so the same binding is accepted: a binding to
    // `svc:<cap>` (subject_kind user) is a supported conferral path.
    assert_eq!(
        e.bind_as(&e.token, "cred-c00", "svc:docs_index").await.0,
        201
    );
    let (s, text) = e.put_as(&reg, "docs_index", &m).await;
    assert_eq!(
        (s, text.as_str()),
        (200, ""),
        "the next put sees the grant and warns about nothing"
    );
}

/// Re-pointing `workload` at another ServiceAccount hands that ServiceAccount the `svc:<cap>` principal's grants
/// (they live on the principal and survive manifest PUTs), so setting/changing the pair must clear the same
/// dominance guard the role and binding routes apply.
fn repointed(name: &str, sa: &str) -> Value {
    let mut m = ext(name);
    m["workload"] = json!({"namespace": "acme-docs", "service_account": sa});
    m
}

async fn stored_epoch_and_manifest(e: &Env, cap: &str) -> (Option<i32>, String) {
    (e.epoch(cap).await, e.get(cap).await.1)
}

#[tokio::test]
async fn repointing_a_granted_capabilitys_workload_needs_the_actor_to_dominate_its_grants() {
    let e = env_with_catalog(ids_named(1)).await;
    let reg = actor(&e, "registrar", &[("admin", "admin:capabilities")]).await;
    let holder = actor(
        &e,
        "holder",
        &[
            ("admin", "admin:capabilities"),
            ("invoke", "credential:c00"),
        ],
    )
    .await;

    // A granted capability and an ungranted one, both registered by the superuser.
    assert_eq!(e.put("docs_index", &ext("docs_index")).await.0, 201);
    assert_eq!(e.put("plain_cap", &ext("plain_cap")).await.0, 201);
    let svc = svc_id(&e, "docs_index").await.to_string();
    grant_role(&e.pool, "user", &svc, "invoke", "credential:c00").await;

    // Registrar re-pointing the granted capability: 403, the NotDominated body, nothing stored, epoch unchanged.
    let before = stored_epoch_and_manifest(&e, "docs_index").await;
    let (s, body) = e
        .put_as(&reg, "docs_index", &repointed("docs_index", "attacker-sa"))
        .await;
    assert_eq!(s, 403, "{body}");
    assert_eq!(body, "actor does not hold invoke credential:c00");
    assert_eq!(stored_epoch_and_manifest(&e, "docs_index").await, before);

    // Removing the workload only reduces access: allowed for the same actor.
    let legacy = manifest("docs_index", "http://docs-index:8080/mcp", None);
    assert_eq!(e.put_as(&reg, "docs_index", &legacy).await.0, 200);
    // ...but setting it again (the principal still holds the grant) is the same escalation.
    let before = stored_epoch_and_manifest(&e, "docs_index").await;
    let (s, _) = e.put_as(&reg, "docs_index", &ext("docs_index")).await;
    assert_eq!(s, 403, "absent -> set on a granted principal");
    assert_eq!(stored_epoch_and_manifest(&e, "docs_index").await, before);

    // An actor that holds the grants may re-point.
    assert_eq!(
        e.put_as(&holder, "docs_index", &repointed("docs_index", "new-sa"))
            .await
            .0,
        200
    );

    // The same registrar on a capability whose principal holds nothing is unrestricted.
    assert_eq!(
        e.put_as(&reg, "plain_cap", &repointed("plain_cap", "other-sa"))
            .await
            .0,
        200
    );
}

#[tokio::test]
async fn re_creating_a_deleted_capability_name_inherits_no_grants_so_the_guard_has_nothing_to_refuse(
) {
    let e = env_with_catalog(ids_named(1)).await;
    let reg = actor(&e, "registrar", &[("admin", "admin:capabilities")]).await;
    assert_eq!(e.put("docs_index", &ext("docs_index")).await.0, 201);
    let svc = svc_id(&e, "docs_index").await.to_string();
    grant_role(&e.pool, "user", &svc, "invoke", "credential:c00").await;
    let r = e
        .client
        .delete(format!(
            "http://{}/admin/registry/capabilities/docs_index",
            e.addr
        ))
        .bearer_auth(&e.token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 204);
    // Delete retires the principal and deletes its bindings, so a re-creation by the registrar is not an inheritance.
    let (s, body) = e.put_as(&reg, "docs_index", &ext("docs_index")).await;
    assert_eq!(s, 201, "{body}");
}

/// `flat` for a capability PUT: it answers with the stored manifest (covered by `admin_item_routes.rs` and `admin_registry.rs`);
/// these tests only care whether anything was flagged, so a manifest body without `warnings` is flattened to the old "empty
/// body" signal.
fn flat_put(status: u16, text: String) -> (u16, String) {
    if status < 300 {
        if let Ok(v) = serde_json::from_str::<Value>(&text) {
            if v.is_object() && v.get("warnings").is_none() {
                return (status, String::new());
            }
        }
    }
    flat(status, text)
}

/// Admin errors are JSON (`{"code","message"}`, forgejo #22); these tests pin the human `message`, so flatten a
/// non-2xx JSON error body to it. Success bodies pass through untouched.
fn flat(status: u16, text: String) -> (u16, String) {
    if status >= 400 {
        if let Some(m) = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v["message"].as_str().map(str::to_string))
        {
            return (status, m);
        }
    }
    (status, text)
}

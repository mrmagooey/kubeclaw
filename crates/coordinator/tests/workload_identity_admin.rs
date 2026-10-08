//! G6a registration (docs/specs/2026-10-07-v2-workload-identity.md §4-§6, §9): the admin put route for a capability
//! that declares `workload`, and (Task 4) the service-token mint/rotate routes and CLI for it. A real admin REST server
//! over a real Postgres; no gateway here (the exchange has its own suite).
mod common;

use common::{grant_role, http_login, spawn_admin_server};
use serde_json::{json, Value};
use sqlx::PgPool;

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
    manifest(
        name,
        &format!("http://{dns}.acme-docs.svc.cluster.local:8080/mcp"),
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
        (r.status().as_u16(), r.text().await.unwrap_or_default())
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
        (r.status().as_u16(), r.text().await.unwrap_or_default())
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
        ("http://x.other.svc.cluster.local/mcp", "acme-docs", "endpoint host must be exactly <service>.acme-docs.svc.cluster.local (got \"x.other.svc.cluster.local\")"),
        ("http://x.acme-docs.svc/mcp", "acme-docs", "(got \"x.acme-docs.svc\")"),
        ("http://x/mcp", "acme-docs", "(got \"x\")"),
        ("http://x.acme-docs.svc.cluster.local.attacker.example/mcp", "acme-docs", "endpoint host must be exactly"),
        ("http://x.acme-docs.svc.cluster.local%2eattacker.example/mcp", "acme-docs", "endpoint host must be exactly"),
        ("http://a.x.acme-docs.svc.cluster.local/mcp", "acme-docs", "endpoint host must be exactly"),
        ("http://acme-docs.svc.cluster.local/mcp", "acme-docs", "endpoint host must be exactly"),
        ("http://u:p@x.acme-docs.svc.cluster.local/mcp", "acme-docs", "endpoint must not contain userinfo"),
        ("http://10.0.0.5:8080/mcp", "acme-docs", "endpoint host must be the service's DNS name, not an IP address"),
        ("http://[::1]:8080/mcp", "acme-docs", "endpoint host must be the service's DNS name, not an IP address"),
        ("ftp://x.acme-docs.svc.cluster.local/mcp", "acme-docs", "endpoint scheme must be http or https, got \"ftp\""),
        // The schema's `format: uri` MAY already refuse this (jsonschema validates formats per draft), so only the
        // status is asserted; the `endpoint is not a valid URL` text is pinned by the `endpoint_errors` unit test.
        ("not a url", "acme-docs", ""),
    ] {
        let (s, text) = e.put("probe", &manifest("probe", endpoint, Some((ns, "probe")))).await;
        assert_eq!(s, 400, "{endpoint}: {text}");
        assert!(text.contains(want), "{endpoint}: want {want:?} in {text:?}");
        assert_eq!(e.get("probe").await.0, 404, "{endpoint}: a refused put stores nothing");
        assert_eq!(e.epoch("probe").await, None, "{endpoint}: and creates no principal");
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
        text.contains("endpoint scheme must be http or https, got \"ftp\""),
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
        serde_json::from_str::<Value>(&text).unwrap(),
        json!({"warnings": [warning]})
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
        (r.status().as_u16(), r.text().await.unwrap_or_default())
    }
}

const MINT_REFUSED: &str = "capability \"docs_index\" declares workload identity; obtain the service token by exchange, or remove \"workload\" from the manifest to use manual tokens";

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

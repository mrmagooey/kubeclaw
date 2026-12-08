//! Integration tests for the tool output rule admin routes (crates/coordinator/src/admin/tool_output_rule_routes.rs;
//! docs/specs/2026-11-29-v2-tool-output-rules.md 6.3, 9.3, 10): a real admin REST server and a real Postgres.

mod common;

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::Argon2;
use common::{grant_role, shared_log_buf, spawn_admin_server_with_turns};
use kubeclaw_coordinator::output_rules::Shape;
use kubeclaw_coordinator::turn::control::TurnControl;
use kubeclaw_store::tool_output_rule::{Matcher, NewRule};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

const PASSWORD: &str = "correct horse battery 1";

async fn seed_user(pool: &PgPool, username: &str) -> Uuid {
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default().hash_password(PASSWORD.as_bytes(), &salt).unwrap().to_string();
    sqlx::query_scalar(r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2) RETURNING id"#)
        .bind(username)
        .bind(hash)
        .fetch_one(pool)
        .await
        .unwrap()
}

struct Fixture {
    addr: std::net::SocketAddr,
    client: reqwest::Client,
    pool: PgPool,
    turns: Arc<TurnControl>,
    _guard: kubeclaw_test_support::Guard,
}

impl Fixture {
    async fn new() -> Self {
        shared_log_buf();
        let (pool, guard) = kubeclaw_test_support::fresh_db().await;
        let turns = Arc::new(TurnControl::default());
        let addr = spawn_admin_server_with_turns(pool.clone(), turns.clone()).await;
        Self { addr, client: reqwest::Client::new(), pool, turns, _guard: guard }
    }

    /// A user holding `grants` (verb, resource), logged in; returns the bearer token and the user id.
    async fn user(&self, name: &str, grants: &[(&str, &str)]) -> (String, Uuid) {
        let id = seed_user(&self.pool, name).await;
        for (verb, resource) in grants {
            grant_role(&self.pool, "user", &id.to_string(), verb, resource).await;
        }
        let token = common::http_login(self.addr, name, PASSWORD).await;
        (token, id)
    }

    async fn admin(&self) -> (String, Uuid) {
        self.user("admin", &[("admin", "admin:tool_output_rules")]).await
    }

    fn url(&self, tail: &str) -> String {
        format!("http://{}/admin/tool-output-rules{tail}", self.addr)
    }

    async fn put(&self, token: &str, name: &str, body: &Value) -> reqwest::Response {
        self.client.put(self.url(&format!("/{name}"))).bearer_auth(token).json(body).send().await.unwrap()
    }

    async fn get(&self, token: &str, tail: &str) -> reqwest::Response {
        self.client.get(self.url(tail)).bearer_auth(token).send().await.unwrap()
    }

    async fn delete(&self, token: &str, name: &str) -> reqwest::Response {
        self.client.delete(self.url(&format!("/{name}"))).bearer_auth(token).send().await.unwrap()
    }
}

fn rule(name: &str) -> Value {
    json!({"name": name, "matcher": {"kind": "literal", "value": "hunter2"}, "action": "redact", "tools": ["*"]})
}

fn with(name: &str, extra: Value) -> Value {
    let mut b = rule(name);
    for (k, v) in extra.as_object().unwrap() {
        b[k] = v.clone();
    }
    b
}

async fn field_error(resp: reqwest::Response) -> (String, String) {
    assert_eq!(resp.status(), 400);
    let e = common::admin_error(resp).await;
    // An unknown member is `unknown_field` like everywhere else; any other refusal is `invalid_rule`.
    let want = if e["message"] == "unknown field" { "unknown_field" } else { "invalid_rule" };
    assert_eq!(e["code"], want, "{e}");
    (e["field"].as_str().unwrap_or_default().to_string(), e["message"].as_str().unwrap().to_string())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grant_enforcement_every_route_and_verb() {
    let f = Fixture::new().await;
    let (admin, _) = f.admin().await;
    assert_eq!(f.put(&admin, "r1", &rule("r1")).await.status(), 201);

    let (none, _) = f.user("nobody", &[]).await;
    assert_eq!(f.get(&none, "").await.status(), 403);
    assert_eq!(f.get(&none, "/r1").await.status(), 403);
    assert_eq!(f.put(&none, "r2", &rule("r2")).await.status(), 403);
    assert_eq!(f.delete(&none, "r1").await.status(), 403);
    let denied = common::admin_error(f.get(&none, "").await).await;
    assert_eq!(denied["required_permission"], "admin:tool_output_rules");

    let (reader, _) = f.user("reader", &[("read", "admin:tool_output_rules")]).await;
    assert_eq!(f.get(&reader, "").await.status(), 200);
    assert_eq!(f.get(&reader, "/r1").await.status(), 200);
    assert_eq!(f.put(&reader, "r2", &rule("r2")).await.status(), 403);
    assert_eq!(f.delete(&reader, "r1").await.status(), 403);

    let (star, _) = f.user("star", &[("admin", "admin:*")]).await;
    assert_eq!(f.put(&star, "r3", &rule("r3")).await.status(), 201);
    assert_eq!(f.get(&star, "/r3").await.status(), 200);
    assert_eq!(f.delete(&star, "r3").await.status(), 204);

    // No other admin resource implies it, whatever the verb.
    let others: Vec<(&str, &str)> = ["tools", "sandboxes", "volumes", "tasks", "turns", "secrets", "audit", "roles"]
        .iter()
        .map(|r| ("admin", Box::leak(format!("admin:{r}").into_boxed_str()) as &str))
        .collect();
    let (other, _) = f.user("other", &others).await;
    assert_eq!(f.get(&other, "").await.status(), 403);
    assert_eq!(f.put(&other, "r4", &rule("r4")).await.status(), 403);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn put_created_then_updated() {
    let f = Fixture::new().await;
    let (admin, _) = f.admin().await;
    let created = f.put(&admin, "r1", &with("r1", json!({"label": "Pw", "tools": ["b__x", "a__y"]}))).await;
    assert_eq!(created.status(), 201);
    let c: Value = created.json().await.unwrap();
    assert_eq!(c["name"], "r1");
    assert_eq!(c["matcher"], json!({"kind": "literal", "value": "hunter2"}));
    assert_eq!(c["tools"], json!(["a__y", "b__x"]));
    assert_eq!((c["label"].as_str(), c["rich"].as_str(), c["enabled"].as_bool()), (Some("Pw"), Some("keep"), Some(true)));
    assert!(c["warnings"].as_array().unwrap().iter().all(|w| w.is_string()));
    assert!(c["created_at"].is_string() && c["updated_at"].is_string());

    let updated = f.put(&admin, "r1", &with("r1", json!({"action": "withhold", "tools": ["*"]}))).await;
    assert_eq!(updated.status(), 200);
    let u: Value = updated.json().await.unwrap();
    assert_eq!(u["action"], "withhold");
    assert_eq!(u["created_at"], c["created_at"]);
    assert_ne!(u["updated_at"], c["updated_at"]);
    assert_eq!(u["label"], Value::Null);

    // Pagination by name.
    for n in ["r2", "r3", "r4"] {
        assert_eq!(f.put(&admin, n, &rule(n)).await.status(), 201);
    }
    let p1: Value = f.get(&admin, "?limit=3").await.json().await.unwrap();
    let names = |v: &Value| v["items"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(names(&p1), ["r1", "r2", "r3"]);
    let cursor = p1["next_cursor"].as_str().unwrap().to_string();
    let p2: Value = f.get(&admin, &format!("?limit=3&cursor={cursor}")).await.json().await.unwrap();
    assert_eq!(names(&p2), ["r4"]);
    assert_eq!(p2["next_cursor"], Value::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn put_field_errors() {
    let f = Fixture::new().await;
    let (admin, _) = f.admin().await;
    let regex = |p: &str| with("r1", json!({"matcher": {"kind": "regex", "value": p}}));
    let cases: Vec<(&str, Value, &str)> = vec![
        ("name mismatch", with("other", json!({})), "name"),
        ("matcher.kind", with("r1", json!({"matcher": {"kind": "glob", "value": "x"}})), "matcher.kind"),
        ("value empty", with("r1", json!({"matcher": {"kind": "literal", "value": ""}})), "matcher.value"),
        ("value 1025", with("r1", json!({"matcher": {"kind": "literal", "value": "x".repeat(1025)}})), "matcher.value"),
        ("invalid regex", regex("(unclosed"), "matcher.value"),
        ("over-limit regex", regex(r"[a-z]{1000}{1000}"), "matcher.value"),
        ("empty-matching regex", regex("a*"), "matcher.value"),
        ("byte regex", regex(r"(?-u)\xff"), "matcher.value"),
        ("action", with("r1", json!({"action": "delete"})), "action"),
        ("tools empty", with("r1", json!({"tools": []})), "tools"),
        ("tools[1]", with("r1", json!({"tools": ["ok", "a b"]})), "tools[1]"),
        ("tools star mixed", with("r1", json!({"tools": ["*", "a"]})), "tools[0]"),
        ("label", with("r1", json!({"label": "bad!"})), "label"),
        ("rich", with("r1", json!({"rich": "maybe"})), "rich"),
        ("enabled", with("r1", json!({"enabled": "yes"})), "enabled"),
        ("unknown field", with("r1", json!({"surprise": 1})), "surprise"),
    ];
    for (what, body, field) in cases {
        let name = body["name"].as_str().unwrap_or("r1");
        let path = if what == "name mismatch" { "r1" } else { name };
        let (got, message) = field_error(f.put(&admin, path, &body).await).await;
        assert_eq!(got, field, "{what}: {message}");
        assert!(!message.contains("hunter2"), "{what}: {message}");
    }
    let all: Value = f.get(&admin, "").await.json().await.unwrap();
    assert!(all["items"].as_array().unwrap().is_empty(), "nothing was stored");
}

fn new_rule(name: &str, pattern: &str) -> NewRule {
    NewRule {
        name: name.to_string(),
        matcher: Matcher { kind: "regex".into(), value: pattern.to_string() },
        action: "redact".into(),
        tools: vec!["*".into()],
        label: None,
        rich: "keep".into(),
        enabled: true,
        apply_to_nested: false,
    }
}

/// `\w{16}` rules compile together up to 83; the 84th makes the set too large.
fn wide(i: usize) -> String {
    format!(r"\w{{16}}k{i}")
}

fn wide_body(i: usize) -> Value {
    with(&format!("r{i:03}"), json!({"matcher": {"kind": "regex", "value": wide(i)}}))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_too_large_is_400_on_matcher_value() {
    let f = Fixture::new().await;
    let (admin, _) = f.admin().await;
    for i in 0..82 {
        kubeclaw_store::tool_output_rule::put(&f.pool, &new_rule(&format!("r{i:03}"), &wide(i))).await.unwrap();
    }
    assert_eq!(f.put(&admin, "r082", &wide_body(82)).await.status(), 201, "the 83rd fits");
    let (field, message) = field_error(f.put(&admin, "r083", &wide_body(83)).await).await;
    assert_eq!(field, "matcher.value");
    assert!(message.starts_with("the 84 enabled regex rules are too large to compile together"), "{message}");
    assert!(message.contains("[A-Za-z0-9_]") && message.contains("(?-u:\\w)") && message.contains("disabling or deleting"), "{message}");
    assert!(kubeclaw_store::tool_output_rule::get(&f.pool, "r083").await.unwrap().is_none());
    // A disabled rule is outside the set; an update of an existing rule keeps the count.
    let mut off = wide_body(83);
    off["enabled"] = json!(false);
    assert_eq!(f.put(&admin, "r083", &off).await.status(), 201);
    assert_eq!(f.put(&admin, "r000", &wide_body(0)).await.status(), 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_puts_cannot_together_exceed_the_set_limit() {
    let f = Fixture::new().await;
    let (admin, _) = f.admin().await;
    for i in 0..82 {
        kubeclaw_store::tool_output_rule::put(&f.pool, &new_rule(&format!("r{i:03}"), &wide(i))).await.unwrap();
    }
    // Each of these is fine alone (83 rules); together they are 84.
    let (a, b) = (wide_body(82), wide_body(83));
    let (ra, rb) = tokio::join!(f.put(&admin, "r082", &a), f.put(&admin, "r083", &b));
    let mut statuses = [ra.status().as_u16(), rb.status().as_u16()];
    statuses.sort();
    assert_eq!(statuses, [201, 400]);
    let stored = kubeclaw_store::tool_output_rule::list(&f.pool).await.unwrap();
    assert_eq!(stored.len(), 83);
    assert!(kubeclaw_coordinator::output_rules::validate::compile_check(&stored).is_ok(), "the stored set stays compilable");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_put_into_an_already_uncompilable_set_says_so() {
    let f = Fixture::new().await;
    let (admin, _) = f.admin().await;
    for i in 0..84 {
        kubeclaw_store::tool_output_rule::put(&f.pool, &new_rule(&format!("r{i:03}"), &wide(i))).await.unwrap();
    }
    let (_, message) = field_error(f.put(&admin, "x1", &with("x1", json!({"matcher": {"kind": "regex", "value": "abc[0-9]"}}))).await).await;
    assert!(message.contains("already too large") && message.contains("DELETE rules"), "{message}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idempotent_put_audits_unchanged() {
    let f = Fixture::new().await;
    let (admin, _) = f.admin().await;
    assert_eq!(f.put(&admin, "r1", &rule("r1")).await.status(), 201);
    assert_eq!(f.put(&admin, "r1", &rule("r1")).await.status(), 200);
    let reasons: Vec<String> = audit_rows(&f.pool).await.into_iter().map(|r| r.3).collect();
    assert_eq!(reasons, ["created", "unchanged"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn too_many_rules_at_the_101st() {
    let f = Fixture::new().await;
    let (admin, _) = f.admin().await;
    for i in 0..100 {
        let mut r = new_rule(&format!("r{i:03}"), "x");
        r.matcher = Matcher { kind: "literal".into(), value: format!("v{i}") };
        r.enabled = i % 2 == 0;
        kubeclaw_store::tool_output_rule::put(&f.pool, &r).await.unwrap();
    }
    let resp = f.put(&admin, "one-more", &rule("one-more")).await;
    assert_eq!(resp.status(), 409);
    let e = common::admin_error(resp).await;
    assert_eq!(e["code"], "too_many_rules");
    // Updating an existing rule at the limit is fine.
    assert_eq!(f.put(&admin, "r001", &rule("r001")).await.status(), 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn put_warnings() {
    let f = Fixture::new().await;
    let (admin, _) = f.admin().await;
    common::insert_tool(&f.pool, "known_tool").await;
    common::seed_capability(&f.pool, "cap", "http://cap.invalid", &[]).await;
    let warnings = |v: Value| v["warnings"].as_array().unwrap().iter().map(|w| w.as_str().unwrap().to_string()).collect::<Vec<_>>();

    let r: Value = f
        .put(&admin, "w1", &with("w1", json!({"tools": ["nope__x", "no_such", "kubeclaw/run_agent", "cap__t", "known_tool"]})))
        .await
        .json()
        .await
        .unwrap();
    let w = warnings(r);
    assert_eq!(w.len(), 2, "{w:?}");
    assert!(w.iter().any(|m| m.contains("nope__x")) && w.iter().any(|m| m.contains("no_such")), "{w:?}");

    let r: Value = f.put(&admin, "w2", &with("w2", json!({"action": "withhold", "rich": "drop"}))).await.json().await.unwrap();
    let w = warnings(r);
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("rich"), "{w:?}");

    let r: Value = f
        .put(&admin, "w3", &with("w3", json!({"enabled": false, "action": "withhold", "rich": "drop", "tools": ["nope__x"]})))
        .await
        .json()
        .await
        .unwrap();
    assert!(warnings(r).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_unknown_is_404_not_found_and_delete_204_then_404() {
    let f = Fixture::new().await;
    let (admin, _) = f.admin().await;
    let resp = f.get(&admin, "/ghost").await;
    assert_eq!(resp.status(), 404);
    assert_eq!(common::admin_error(resp).await["code"], "not_found");
    assert_eq!(f.put(&admin, "r1", &rule("r1")).await.status(), 201);
    assert_eq!(f.delete(&admin, "r1").await.status(), 204);
    let again = f.delete(&admin, "r1").await;
    // The repeat of a delete is 204.
    assert_eq!(again.status(), 204);
    assert_eq!(f.get(&admin, "/r1").await.status(), 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn put_applies_to_the_next_call() {
    let f = Fixture::new().await;
    let (admin, _) = f.admin().await;
    let rules = f.turns.output_rules().clone();
    let run = |rules: Arc<kubeclaw_coordinator::output_rules::OutputRules>| async move {
        rules.apply(Value::String("pw hunter2".into()), Shape::Plain, Some("t")).await
    };
    assert_eq!(run(rules.clone()).await.value, json!("pw hunter2"));
    assert_eq!(f.put(&admin, "r1", &with("r1", json!({"tools": ["t"]}))).await.status(), 201);
    assert_eq!(run(rules.clone()).await.value, json!("pw [redacted]"));
    assert_eq!(f.delete(&admin, "r1").await.status(), 204);
    assert_eq!(run(rules).await.value, json!("pw hunter2"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_and_list_report_hits_since_process_start() {
    let f = Fixture::new().await;
    let (admin, _) = f.admin().await;
    assert_eq!(f.put(&admin, "r1", &rule("r1")).await.status(), 201);
    assert_eq!(f.put(&admin, "r2", &with("r2", json!({"matcher": {"kind": "literal", "value": "never-seen"}}))).await.status(), 201);
    let before: Value = f.get(&admin, "/r1").await.json().await.unwrap();
    assert_eq!(before["hits"], 0);
    let rules = f.turns.output_rules();
    for _ in 0..3 {
        rules.apply(Value::String("hunter2".into()), Shape::Plain, Some("t")).await;
    }
    let one: Value = f.get(&admin, "/r1").await.json().await.unwrap();
    assert_eq!(one["hits"], 3);
    let list: Value = f.get(&admin, "").await.json().await.unwrap();
    let hits: Vec<(String, u64)> =
        list["items"].as_array().unwrap().iter().map(|r| (r["name"].as_str().unwrap().into(), r["hits"].as_u64().unwrap())).collect();
    assert_eq!(hits, [("r1".to_string(), 3), ("r2".to_string(), 0)]);
    // The PUT response is the stored rule, not a counter view.
    assert!(f.put(&admin, "r1", &rule("r1")).await.json::<Value>().await.unwrap().get("hits").is_none());
    // The unauthenticated metrics text carries no rule name.
    let metrics = kubeclaw_coordinator::metrics::render_all();
    assert!(metrics.contains("kubeclaw_tool_output_rule_hits_total{action=\"redact\"}"), "{metrics}");
    assert!(!metrics.contains("rule=") && !metrics.contains("\"r1\""), "{metrics}");
}

async fn audit_rows(pool: &PgPool) -> Vec<(String, String, String, String, Option<String>)> {
    sqlx::query_as(
        "SELECT verb, resource, verdict, reason, via FROM authz_audit WHERE resource LIKE 'tool_output_rule:%' ORDER BY created_at, id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_rows_hold_names_not_values() {
    let f = Fixture::new().await;
    let (admin, admin_id) = f.admin().await;
    let secret = "TOPSECRET-matcher-value";
    let body = |action: &str, tools: Value| {
        with("r1", json!({"matcher": {"kind": "literal", "value": secret}, "action": action, "tools": tools}))
    };
    assert_eq!(f.put(&admin, "r1", &body("redact", json!(["*"]))).await.status(), 201);
    assert_eq!(f.put(&admin, "r1", &body("withhold", json!(["a__b"]))).await.status(), 200);
    assert_eq!(f.delete(&admin, "r1").await.status(), 204);
    let rows = audit_rows(&f.pool).await;
    let expect = |reason: &str| ("admin".to_string(), "tool_output_rule:r1".to_string(), "allow".to_string(), reason.to_string(), Some("admin".to_string()));
    assert_eq!(rows, [expect("created"), expect("updated: action,tools"), expect("deleted")]);
    let principals: Vec<Uuid> =
        sqlx::query_scalar("SELECT principal FROM authz_audit WHERE resource = 'tool_output_rule:r1'").fetch_all(&f.pool).await.unwrap();
    assert!(principals.iter().all(|p| *p == admin_id));
    let log = String::from_utf8_lossy(&shared_log_buf().lock().unwrap()).to_string();
    assert!(!log.contains(secret), "the matcher value reached a log line");
    assert!(!rows.iter().any(|r| r.3.contains(secret)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_audit_insert_does_not_undo_the_write() {
    let f = Fixture::new().await;
    let (admin, _) = f.admin().await;
    sqlx::query(
        "CREATE FUNCTION refuse_rule_audit() RETURNS trigger AS $$ BEGIN \
         IF NEW.resource LIKE 'tool_output_rule:%' THEN RAISE EXCEPTION 'audit refused'; END IF; RETURN NEW; END $$ LANGUAGE plpgsql",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query("CREATE TRIGGER refuse_rule_audit BEFORE INSERT ON authz_audit FOR EACH ROW EXECUTE FUNCTION refuse_rule_audit()")
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(f.put(&admin, "r1", &rule("r1")).await.status(), 201);
    assert_eq!(f.get(&admin, "/r1").await.status(), 200);
    assert!(audit_rows(&f.pool).await.is_empty());
    assert_eq!(f.delete(&admin, "r1").await.status(), 204);
    assert_eq!(f.get(&admin, "/r1").await.status(), 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matcher_value_is_returned_to_a_reader() {
    let f = Fixture::new().await;
    let (admin, _) = f.admin().await;
    assert_eq!(f.put(&admin, "r1", &rule("r1")).await.status(), 201);
    let (reader, _) = f.user("reader", &[("read", "admin:tool_output_rules")]).await;
    let one: Value = f.get(&reader, "/r1").await.json().await.unwrap();
    assert_eq!(one["matcher"], json!({"kind": "literal", "value": "hunter2"}));
    let list: Value = f.get(&reader, "").await.json().await.unwrap();
    assert_eq!(list["items"][0]["matcher"]["value"], "hunter2");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn put_and_get_carry_apply_to_nested() {
    let f = Fixture::new().await;
    let (admin, _) = f.admin().await;
    let absent = f.put(&admin, "r1", &rule("r1")).await;
    assert_eq!(absent.status(), 201);
    let body: Value = absent.json().await.unwrap();
    assert_eq!(body["apply_to_nested"], false, "{body}");
    let on = f.put(&admin, "r1", &with("r1", json!({"apply_to_nested": true}))).await;
    assert_eq!(on.status(), 200);
    let body: Value = on.json().await.unwrap();
    assert_eq!(body["apply_to_nested"], true, "{body}");
    let got: Value = f.get(&admin, "/r1").await.json().await.unwrap();
    assert_eq!(got["apply_to_nested"], true, "{got}");
    let listed: Value = f.get(&admin, "").await.json().await.unwrap();
    assert_eq!(listed["items"][0]["apply_to_nested"], true, "{listed}");
    // A replace that omits the field resets it to false.
    assert_eq!(f.put(&admin, "r1", &rule("r1")).await.status(), 200);
    let got: Value = f.get(&admin, "/r1").await.json().await.unwrap();
    assert_eq!(got["apply_to_nested"], false, "{got}");
    let (field, message) = field_error(f.put(&admin, "r1", &with("r1", json!({"apply_to_nested": "yes"}))).await).await;
    assert_eq!((field.as_str(), message.as_str()), ("apply_to_nested", "must be a boolean"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_field_still_rejected() {
    let f = Fixture::new().await;
    let (admin, _) = f.admin().await;
    let (field, message) = field_error(f.put(&admin, "r1", &with("r1", json!({"apply_to_nesting": true}))).await).await;
    assert_eq!((field.as_str(), message.as_str()), ("apply_to_nesting", "unknown field"));
}

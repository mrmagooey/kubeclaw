//! The three user service tools through a real turn loop and Postgres (secret backends spec 5.4; P10).
mod common;

use std::sync::{Arc, Mutex};

use common::{
    done, grant_role, insert_channel, insert_user, result_text, test_deps, tool_call, turn_ctx,
};
use kubeclaw_broker::secrets::HostBinding;
use kubeclaw_broker::service_policy::ServicePolicy;
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::secrets::lifecycle::LifecycleDeps;
use kubeclaw_coordinator::secrets::resolve::TurnOrigin;
use kubeclaw_coordinator::secrets::user_services::{
    DeleteOutcome, LifecycleDeleter, ServiceAddBuiltin, ServiceDeleter, ServiceRemoveBuiltin,
    ServicesListBuiltin, UserServicesCtx,
};
use kubeclaw_coordinator::secrets::writer::{FakeSecretWriter, SecretWriteError, SecretWriter};
use kubeclaw_coordinator::secrets::BackendKind;
use kubeclaw_coordinator::turn::tools::BuiltinTool;
use kubeclaw_coordinator::turn::{run_turn, TurnContext, TurnDeps};
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use uuid::Uuid;
use zeroize::Zeroizing;

const CHAN: &str = "chan-a";

#[derive(Default)]
struct W {
    deletes: Mutex<Vec<(Option<Uuid>, String)>>,
    fail: Mutex<bool>,
    /// Answers every delete like the broker's `file` backend (409 `backend_read_only`).
    read_only: Mutex<bool>,
}
#[async_trait::async_trait]
impl SecretWriter for W {
    async fn put(
        &self,
        _o: Option<Uuid>,
        _k: &str,
        _v: Zeroizing<String>,
        _b: Option<HostBinding>,
    ) -> Result<u64, SecretWriteError> {
        Ok(1)
    }
    async fn delete(&self, o: Option<Uuid>, k: &str) -> Result<(), SecretWriteError> {
        if *self.read_only.lock().unwrap() {
            return Err(SecretWriteError::ReadOnlyBackend);
        }
        if *self.fail.lock().unwrap() {
            return Err(SecretWriteError::Unavailable("down".into()));
        }
        self.deletes.lock().unwrap().push((o, k.to_string()));
        Ok(())
    }
}
#[derive(Default)]
struct D {
    removed: Mutex<Vec<Uuid>>,
    defer: Mutex<bool>,
}
#[async_trait::async_trait]
impl ServiceDeleter for D {
    async fn delete_service(&self, id: Uuid) -> anyhow::Result<DeleteOutcome> {
        self.removed.lock().unwrap().push(id);
        Ok(if *self.defer.lock().unwrap() {
            DeleteOutcome::Deferred
        } else {
            DeleteOutcome::Removed
        })
    }
}

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    writer: Arc<W>,
    deleter: Arc<D>,
}

fn policy(max: u32) -> Arc<ServicePolicy> {
    Arc::new(
        serde_json::from_value(serde_json::json!({
            "host_patterns": ["*.acme.test"], "ports": [443], "max_services_per_user": max
        }))
        .unwrap(),
    )
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    World {
        pool,
        _g: g,
        alice,
        writer: Arc::new(W::default()),
        deleter: Arc::new(D::default()),
    }
}

impl World {
    fn ctx(&self, policy: Option<Arc<ServicePolicy>>, catalog: &[&str]) -> Arc<UserServicesCtx> {
        self.ctx_on(policy, catalog, BackendKind::Kubernetes)
    }
    fn ctx_on(
        &self,
        policy: Option<Arc<ServicePolicy>>,
        catalog: &[&str],
        backend: BackendKind,
    ) -> Arc<UserServicesCtx> {
        Arc::new(UserServicesCtx::new(
            self.pool.clone(),
            Arc::new(kubeclaw_policy::SqlPolicyEngine::new(self.pool.clone())),
            policy,
            Arc::new(kubeclaw_broker::Catalog::from_json(&serde_json::json!({
                "entries": catalog.iter().map(|id| serde_json::json!({
                    "id": id, "host": "h.example", "port": 443, "scheme": "https", "position": "header", "base_url_envs": {}
                })).collect::<Vec<_>>()
            })).unwrap()),
            self.writer.clone(),
            self.deleter.clone(),
            backend,
        ))
    }
    async fn grant(&self, who: &PrincipalId, resource: &str) {
        grant_role(&self.pool, "user", &who.0.to_string(), "invoke", resource).await;
        grant_role(&self.pool, "channel_instance", CHAN, "invoke", resource).await;
    }
    async fn grant_tools(&self) {
        for t in ["services_list", "service_add", "service_remove"] {
            self.grant(&self.alice, &format!("tool:kubeclaw/{t}")).await;
        }
    }
    async fn tc(&self, direct: bool) -> TurnContext {
        let mut ctx = turn_ctx(&self.pool, self.alice, CHAN, "dm-1").await;
        ctx.origin = TurnOrigin { direct };
        ctx
    }
    async fn count(&self, owner: Uuid) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM service WHERE owner_user_id = $1")
            .bind(owner)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
    async fn seed(&self, owner: Option<Uuid>, name: &str, scope: &str, status: &str) -> Uuid {
        let id = Uuid::new_v4();
        let shared = (scope == "shared").then_some("ops-key");
        if shared.is_some() {
            sqlx::query("INSERT INTO secret_meta (owner_user_id, key, mode, version, updated_at, updated_by) VALUES (NULL, 'ops-key', 'managed', 1, now(), 'test') ON CONFLICT DO NOTHING")
                .execute(&self.pool).await.unwrap();
        }
        sqlx::query("INSERT INTO service (id, name, owner_user_id, scope, host, port, path_prefix, position, shared_secret, status, created_by, created_at, updated_at) VALUES ($1,$2,$3,$4,'api.acme.test',443,'','{\"type\":\"bearer\"}'::jsonb,$5,$6,'test',now(),now())")
            .bind(id).bind(name).bind(owner).bind(scope).bind(shared).bind(status)
            .execute(&self.pool).await.unwrap();
        id
    }
}

fn deps(pool: &PgPool, llm: Arc<FakeLlm>, builtins: Vec<Arc<dyn BuiltinTool>>) -> TurnDeps {
    let mut d = test_deps(pool.clone());
    d.llm = llm;
    d.builtins = builtins;
    d
}

async fn run(deps: &TurnDeps, ctx: TurnContext) {
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        run_turn(deps, ctx, Some("go".into()), Vec::new()),
    )
    .await
    .expect("no hang")
    .expect("run_turn");
}

/// A call id unique across the whole test: turns in one conversation share history, and `result_text` finds the FIRST match.
fn call_id() -> String {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    format!("c{}", N.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

/// Calls `service_add` through the real turn loop and returns the text the model got back (empty if the turn never got that far).
async fn add(
    w: &World,
    ctx_s: Arc<UserServicesCtx>,
    direct: bool,
    args: serde_json::Value,
) -> String {
    let id = call_id();
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call(&id, "kubeclaw/service_add", args),
        done(),
    ]));
    let d = deps(
        &w.pool,
        llm.clone(),
        vec![Arc::new(ServiceAddBuiltin::new(ctx_s))],
    );
    run(&d, w.tc(direct).await).await;
    match llm.requests().get(1) {
        Some(r) => result_text(r, &id),
        None => String::new(),
    }
}

fn add_args(name: &str) -> serde_json::Value {
    serde_json::json!({"name": name, "url": "https://api.acme.test/v1", "auth": "header:X-Api-Key"})
}

#[tokio::test]
async fn mode_a_without_grants_is_refused() {
    let w = world().await;
    w.grant_tools().await;
    let out = add(&w, w.ctx(Some(policy(5)), &[]), true, add_args("acme")).await;
    assert!(out.contains("not permitted"), "{out}");
    assert_eq!(w.count(w.alice.0).await, 0);
}

#[tokio::test]
async fn mode_b_creates_a_pending_service_with_its_origin() {
    let w = world().await;
    w.grant_tools().await;
    w.grant(&w.alice, "services:propose").await;
    let out = add(&w, w.ctx(Some(policy(5)), &[]), true, add_args("acme")).await;
    let v: serde_json::Value = serde_json::from_str(&out).expect(&out);
    assert_eq!(v["status"], "pending", "{out}");
    assert_eq!(v["name"], "acme");
    assert!(
        v["next_step"].as_str().unwrap().contains("/secret acme"),
        "{out}"
    );
    let row: (String, String, Option<String>, Option<String>, String, i32, String) = sqlx::query_as(
        "SELECT status, host, origin_instance, origin_conversation, scope, port, path_prefix FROM service WHERE name = 'acme'",
    ).fetch_one(&w.pool).await.unwrap();
    assert_eq!(row.0, "pending");
    assert_eq!(row.1, "api.acme.test");
    assert_eq!(row.2.as_deref(), Some(CHAN));
    assert_eq!(row.3.as_deref(), Some("dm-1"));
    assert_eq!(
        (row.4.as_str(), row.5, row.6.as_str()),
        ("per_user", 443, "/v1")
    );
}

#[tokio::test]
async fn mode_c_is_active_at_once_and_wins_when_both_grants_are_held() {
    let w = world().await;
    w.grant_tools().await;
    w.grant(&w.alice, "services:propose").await;
    w.grant(&w.alice, "services:create_own").await;
    let out = add(&w, w.ctx(Some(policy(5)), &[]), true, add_args("acme")).await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&out).unwrap()["status"],
        "active",
        "{out}"
    );
}

#[tokio::test]
async fn p10_policy_absent_refuses_add_even_with_both_grants() {
    let w = world().await;
    w.grant_tools().await;
    w.grant(&w.alice, "services:propose").await;
    w.grant(&w.alice, "services:create_own").await;
    let out = add(&w, w.ctx(None, &[]), true, add_args("acme")).await;
    assert!(out.contains("not enabled"), "{out}");
    assert_eq!(w.count(w.alice.0).await, 0, "no row was created");
    // Positive control: the same call with a policy present creates the service.
    let ok = add(&w, w.ctx(Some(policy(5)), &[]), true, add_args("acme")).await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&ok).unwrap()["status"],
        "active",
        "{ok}"
    );
    assert_eq!(w.count(w.alice.0).await, 1);
}

/// Names of the tools the model was offered on the first request of a turn.
async fn offered_tools(w: &World, direct: bool) -> Vec<String> {
    let llm = Arc::new(FakeLlm::scripted(vec![done()]));
    let c = w.ctx(Some(policy(5)), &[]);
    let builtins: Vec<Arc<dyn BuiltinTool>> = vec![
        Arc::new(ServicesListBuiltin::new(c.clone())),
        Arc::new(ServiceAddBuiltin::new(c.clone())),
        Arc::new(ServiceRemoveBuiltin::new(c.clone())),
    ];
    run(&deps(&w.pool, llm.clone(), builtins), w.tc(direct).await).await;
    llm.requests()[0]
        .tools
        .iter()
        .map(|t| t.name.clone())
        .collect()
}

#[tokio::test]
async fn tools_are_offered_only_in_direct_turns() {
    let w = world().await;
    w.grant_tools().await;
    let direct = offered_tools(&w, true).await;
    for t in ["services_list", "service_add", "service_remove"] {
        assert!(
            direct.iter().any(|n| n == &format!("kubeclaw/{t}")),
            "{t} missing in a DIRECT turn: {direct:?}"
        );
    }
    let group = offered_tools(&w, false).await;
    assert!(
        !group.iter().any(|n| n.starts_with("kubeclaw/service")),
        "no service tool may be offered outside a DIRECT turn: {group:?}"
    );
}

#[tokio::test]
async fn all_three_tools_refuse_a_call_outside_a_direct_conversation() {
    // Defence in depth: even if a non-DIRECT turn somehow reached `call`, nothing happens.
    let w = world().await;
    w.grant_tools().await;
    w.grant(&w.alice, "services:create_own").await;
    let c = w.ctx(Some(policy(5)), &[]);
    let ctx = w.tc(false).await;
    let meta = || kubeclaw_coordinator::turn::tools::CallMeta { group_size: 1 };
    let add = ServiceAddBuiltin::new(c.clone())
        .call(&ctx, add_args("acme"), meta())
        .await;
    let add_err = add.unwrap_err();
    assert!(add_err.to_string().contains("direct conversation"));
    assert!(add_err.downcast_ref::<kubeclaw_coordinator::turn::tools::ToolError>().is_some(), "marked user-facing");
    assert_eq!(w.count(w.alice.0).await, 0);
    let list = ServicesListBuiltin::new(c.clone())
        .call(&ctx, serde_json::json!({}), meta())
        .await;
    let list_err = list.unwrap_err();
    assert!(list_err.to_string().contains("direct conversation"));
    assert!(list_err.downcast_ref::<kubeclaw_coordinator::turn::tools::ToolError>().is_some(), "marked user-facing");
    let rm = ServiceRemoveBuiltin::new(c.clone())
        .call(&ctx, serde_json::json!({"name": "x"}), meta())
        .await;
    let rm_err = rm.unwrap_err();
    assert!(rm_err.to_string().contains("direct conversation"));
    assert!(rm_err.downcast_ref::<kubeclaw_coordinator::turn::tools::ToolError>().is_some(), "marked user-facing");
}

#[tokio::test]
async fn name_collisions_are_refused() {
    let w = world().await;
    w.grant_tools().await;
    w.grant(&w.alice, "services:create_own").await;
    w.seed(None, "opsvc", "shared", "active").await;
    let c = w.ctx(Some(policy(5)), &["anthropic"]);
    for name in ["anthropic", "opsvc"] {
        let out = add(&w, c.clone(), true, add_args(name)).await;
        assert!(out.contains("not available"), "{name}: {out}");
    }
    let first = add(&w, c.clone(), true, add_args("mine")).await;
    assert!(
        serde_json::from_str::<serde_json::Value>(&first).is_ok(),
        "{first}"
    );
    let dup = add(&w, c.clone(), true, add_args("mine")).await;
    assert!(dup.contains("not available"), "{dup}");
    assert_eq!(w.count(w.alice.0).await, 1);
    // A different user may use the same name for their own service.
    let bob = insert_user(&w.pool, "bob").await;
    w.grant(&bob, "tool:kubeclaw/service_add").await;
    w.grant(&bob, "services:create_own").await;
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "kubeclaw/service_add", add_args("mine")),
        done(),
    ]));
    let d = deps(
        &w.pool,
        llm.clone(),
        vec![Arc::new(ServiceAddBuiltin::new(c.clone()))],
    );
    let mut bctx = turn_ctx(&w.pool, bob, CHAN, "dm-bob").await;
    bctx.origin = TurnOrigin { direct: true };
    run(&d, bctx).await;
    assert!(
        serde_json::from_str::<serde_json::Value>(&result_text(&llm.requests()[1], "c1")).is_ok()
    );
    assert_eq!(w.count(bob.0).await, 1);
}

#[tokio::test]
async fn bad_urls_and_auth_create_nothing() {
    let w = world().await;
    w.grant_tools().await;
    w.grant(&w.alice, "services:create_own").await;
    let c = w.ctx(Some(policy(5)), &[]);
    for args in [
        serde_json::json!({"name":"a","url":"http://api.acme.test","auth":"bearer"}),
        serde_json::json!({"name":"a","url":"https://api.evil.test","auth":"bearer"}),
        serde_json::json!({"name":"a","url":"https://10.0.0.5","auth":"bearer"}),
        serde_json::json!({"name":"a","url":"https://api.acme.test","auth":"header:Host"}),
        serde_json::json!({"name":"A","url":"https://api.acme.test","auth":"bearer"}),
        serde_json::json!({"name":"a","url":"https://api.acme.test","auth":"bearer","extra":1}),
        serde_json::json!({"name":"a","url":"https://api.acme.test"}),
    ] {
        let out = add(&w, c.clone(), true, args.clone()).await;
        assert!(
            serde_json::from_str::<serde_json::Value>(&out)
                .map(|v| v.get("status").is_none())
                .unwrap_or(true),
            "{args}: {out}"
        );
    }
    assert_eq!(w.count(w.alice.0).await, 0);
}

#[tokio::test]
async fn the_per_user_maximum_is_enforced() {
    let w = world().await;
    w.grant_tools().await;
    w.grant(&w.alice, "services:create_own").await;
    let c = w.ctx(Some(policy(2)), &[]);
    for n in ["one", "two"] {
        let out = add(&w, c.clone(), true, add_args(n)).await;
        assert!(out.contains("\"status\""), "{out}");
    }
    let third = add(&w, c.clone(), true, add_args("three")).await;
    assert!(third.contains("maximum"), "{third}");
    assert_eq!(w.count(w.alice.0).await, 2);
}

#[tokio::test]
async fn a_disabled_user_cannot_add() {
    let w = world().await;
    w.grant_tools().await;
    w.grant(&w.alice, "services:create_own").await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.alice.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let out = add(&w, w.ctx(Some(policy(5)), &[]), true, add_args("acme")).await;
    assert!(
        !out.contains("\"status\""),
        "a disabled user must not get a created service: {out}"
    );
    assert_eq!(w.count(w.alice.0).await, 0);
}

/// R11: the pending twin of the disabled-user refusal above, with an active control.
#[tokio::test]
async fn a_pending_user_cannot_add() {
    let w = world().await;
    w.grant_tools().await;
    w.grant(&w.alice, "services:create_own").await;
    let ok = add(&w, w.ctx(Some(policy(5)), &[]), true, add_args("control")).await;
    assert!(ok.contains("\"status\""), "control: an active user can add: {ok}");
    sqlx::query(r#"UPDATE "user" SET status = 'pending' WHERE id = $1"#)
        .bind(w.alice.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let out = add(&w, w.ctx(Some(policy(5)), &[]), true, add_args("acme")).await;
    assert!(
        !out.contains("\"status\""),
        "a pending user must not get a created service: {out}"
    );
    assert_eq!(w.count(w.alice.0).await, 1, "only the control service exists");
}

#[tokio::test]
async fn services_list_shows_own_services_and_active_templates_with_keyed_state() {
    let w = world().await;
    w.grant_tools().await;
    let own = w.seed(Some(w.alice.0), "mine", "per_user", "active").await;
    let tpl = w.seed(None, "shared-tpl", "per_user", "active").await;
    w.seed(None, "hidden-tpl", "per_user", "disabled").await;
    w.seed(None, "opsvc", "shared", "active").await;
    let bob = insert_user(&w.pool, "bob").await;
    w.seed(Some(bob.0), "bobs", "per_user", "active").await;
    sqlx::query("INSERT INTO secret_meta (owner_user_id, key, mode, version, updated_at, updated_by) VALUES ($1, $2, 'managed', 4, now(), 'test')")
        .bind(w.alice.0).bind(own.to_string()).execute(&w.pool).await.unwrap();

    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "kubeclaw/services_list", serde_json::json!({})),
        done(),
    ]));
    let d = deps(
        &w.pool,
        llm.clone(),
        vec![Arc::new(ServicesListBuiltin::new(
            w.ctx(Some(policy(5)), &[]),
        ))],
    );
    run(&d, w.tc(true).await).await;
    let v: serde_json::Value =
        serde_json::from_str(&result_text(&llm.requests()[1], "c1")).unwrap();
    let list = v["services"].as_array().unwrap();
    let names: Vec<&str> = list.iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert_eq!(names.len(), 2, "{v}");
    assert!(
        names.contains(&"mine") && names.contains(&"shared-tpl"),
        "{v}"
    );
    let mine = list.iter().find(|s| s["name"] == "mine").unwrap();
    assert_eq!(
        (
            mine["kind"].as_str(),
            mine["keyed"].as_bool(),
            mine["version"].as_i64()
        ),
        (Some("own"), Some(true), Some(4))
    );
    let t = list.iter().find(|s| s["name"] == "shared-tpl").unwrap();
    assert_eq!(
        (t["kind"].as_str(), t["keyed"].as_bool()),
        (Some("template"), Some(false))
    );
    let _ = tpl;
    assert!(
        !v.to_string().contains("bobs") && !v.to_string().contains("opsvc"),
        "other users' and shared services are not listed"
    );
}

async fn remove(w: &World, name: &str) -> String {
    let id = call_id();
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call(
            &id,
            "kubeclaw/service_remove",
            serde_json::json!({"name": name}),
        ),
        done(),
    ]));
    let d = deps(
        &w.pool,
        llm.clone(),
        vec![Arc::new(ServiceRemoveBuiltin::new(
            w.ctx(Some(policy(5)), &[]),
        ))],
    );
    run(&d, w.tc(true).await).await;
    result_text(&llm.requests()[1], &id)
}

#[tokio::test]
async fn removing_an_own_service_goes_through_the_lifecycle() {
    let w = world().await;
    w.grant_tools().await;
    let own = w.seed(Some(w.alice.0), "mine", "per_user", "active").await;
    let out = remove(&w, "mine").await;
    assert!(out.contains("\"removed\":true"), "{out}");
    assert_eq!(*w.deleter.removed.lock().unwrap(), vec![own]);
    *w.deleter.defer.lock().unwrap() = true;
    let out = remove(&w, "mine").await;
    assert!(out.contains("deleting"), "{out}");
}

#[tokio::test]
async fn removing_a_template_deletes_only_the_callers_key() {
    let w = world().await;
    w.grant_tools().await;
    let tpl = w.seed(None, "shared-tpl", "per_user", "active").await;
    sqlx::query("INSERT INTO secret_meta (owner_user_id, key, mode, version, updated_at, updated_by) VALUES ($1, $2, 'managed', 1, now(), 'test')")
        .bind(w.alice.0).bind(tpl.to_string()).execute(&w.pool).await.unwrap();
    let out = remove(&w, "shared-tpl").await;
    assert!(out.contains("\"removed\":true"), "{out}");
    assert_eq!(
        *w.writer.deletes.lock().unwrap(),
        vec![(Some(w.alice.0), tpl.to_string())]
    );
    let still: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM service WHERE id = $1")
        .bind(tpl)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(still, 1, "the template itself is untouched");
    let meta: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM secret_meta WHERE owner_user_id = $1 AND key = $2",
    )
    .bind(w.alice.0)
    .bind(tpl.to_string())
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(meta, 0);
    assert!(
        w.deleter.removed.lock().unwrap().is_empty(),
        "a template is never deleted by a user"
    );
}

#[tokio::test]
async fn removing_someone_elses_or_an_unknown_service_changes_nothing() {
    let w = world().await;
    w.grant_tools().await;
    let bob = insert_user(&w.pool, "bob").await;
    w.seed(Some(bob.0), "bobs", "per_user", "active").await;
    w.seed(None, "opsvc", "shared", "active").await;
    for name in ["bobs", "opsvc", "nothing", "Bad Name"] {
        let out = remove(&w, name).await;
        assert!(
            out.contains("no such service") || out.contains("Invalid"),
            "{name}: {out}"
        );
    }
    assert!(w.deleter.removed.lock().unwrap().is_empty());
    assert!(w.writer.deletes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_backend_delete_leaves_the_template_metadata_in_place() {
    let w = world().await;
    w.grant_tools().await;
    let tpl = w.seed(None, "shared-tpl", "per_user", "active").await;
    sqlx::query("INSERT INTO secret_meta (owner_user_id, key, mode, version, updated_at, updated_by) VALUES ($1, $2, 'managed', 1, now(), 'test')")
        .bind(w.alice.0).bind(tpl.to_string()).execute(&w.pool).await.unwrap();
    *w.writer.fail.lock().unwrap() = true;
    let out = remove(&w, "shared-tpl").await;
    assert!(!out.contains("\"removed\":true"), "{out}");
    let meta: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM secret_meta WHERE owner_user_id = $1 AND key = $2",
    )
    .bind(w.alice.0)
    .bind(tpl.to_string())
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        meta, 1,
        "metadata must survive a failed backend delete, or the backend key would be orphaned"
    );
}

#[tokio::test]
async fn the_service_add_result_tells_the_model_the_user_sends_the_key() {
    let w = world().await;
    w.grant_tools().await;
    w.grant(&w.alice, "services:create_own").await;
    let out = add(&w, w.ctx(Some(policy(5)), &[]), true, add_args("acme")).await;
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let next = v["next_step"].as_str().unwrap();
    assert!(
        next.contains("/secret acme") && next.contains("themselves") && next.contains("Never ask"),
        "{next}"
    );
}

#[tokio::test]
async fn i2_a_row_over_the_cap_after_the_insert_removes_only_the_losers_own_row() {
    let w = world().await;
    w.grant_tools().await;
    w.grant(&w.alice, "services:create_own").await;
    // Cap 2; alice already has one. The hook places a competing second row between the pre-insert check and the insert, so the
    // post-insert count is 3 (> 2): this call must remove ITS row, and only that one.
    let pool = w.pool.clone();
    let alice = w.alice.0;
    let hook: kubeclaw_coordinator::secrets::user_services::BeforeInsertHook = Arc::new(
        move || {
            let pool = pool.clone();
            Box::pin(async move {
                sqlx::query("INSERT INTO service (name, owner_user_id, scope, host, port, path_prefix, position, status, created_by) VALUES ('racer', $1, 'per_user', 'api.acme.test', 443, '', '{\"type\":\"bearer\"}'::jsonb, 'active', 'test')")
                .bind(alice).execute(&pool).await.unwrap();
            })
        },
    );
    w.seed(Some(w.alice.0), "first", "per_user", "active").await;
    let c = Arc::new(
        UserServicesCtx::new(
            w.pool.clone(),
            Arc::new(kubeclaw_policy::SqlPolicyEngine::new(w.pool.clone())),
            Some(policy(2)),
            Arc::new(
                kubeclaw_broker::Catalog::from_json(&serde_json::json!({"entries": []})).unwrap(),
            ),
            w.writer.clone(),
            w.deleter.clone(),
            BackendKind::Kubernetes,
        )
        .with_before_insert_hook(hook),
    );
    let out = add(&w, c, true, add_args("loser")).await;
    assert!(out.contains("maximum"), "{out}");
    let names: Vec<String> =
        sqlx::query_scalar("SELECT name FROM service WHERE owner_user_id = $1 ORDER BY name")
            .bind(w.alice.0)
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        names,
        vec!["first".to_string(), "racer".to_string()],
        "the cap holds and the others' rows are untouched"
    );
}

async fn grant_user_only(w: &World, who: &PrincipalId, resource: &str) {
    grant_role(&w.pool, "user", &who.0.to_string(), "invoke", resource).await;
}

#[tokio::test]
async fn i3_the_channel_ceiling_bounds_the_mode_grants() {
    // The user holds create_own, the channel's ceiling does not: no mode at all.
    let w = world().await;
    w.grant_tools().await;
    grant_user_only(&w, &w.alice, "services:create_own").await;
    let out = add(&w, w.ctx(Some(policy(5)), &[]), true, add_args("acme")).await;
    assert!(out.contains("not permitted"), "{out}");
    assert_eq!(w.count(w.alice.0).await, 0);
    // The user holds both, the channel only propose: mode B (pending), never C.
    let w = world().await;
    w.grant_tools().await;
    grant_user_only(&w, &w.alice, "services:create_own").await;
    w.grant(&w.alice, "services:propose").await;
    let out = add(&w, w.ctx(Some(policy(5)), &[]), true, add_args("acme")).await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&out).unwrap()["status"],
        "pending",
        "{out}"
    );
}

/// F1: on the `file` backend a key can never be stored, so `service_add` refuses up front in every mode and creates nothing.
#[tokio::test]
async fn f1_service_add_is_refused_on_the_file_backend() {
    let w = world().await;
    w.grant_tools().await;
    w.grant(&w.alice, "services:create_own").await;
    let out = add(
        &w,
        w.ctx_on(Some(policy(5)), &[], BackendKind::File),
        true,
        add_args("acme"),
    )
    .await;
    assert!(out.contains("this deployment cannot store keys"), "{out}");
    assert_eq!(w.count(w.alice.0).await, 0);
}

/// F1: removing a template key through the tool on a read-only backend (nothing stored) still succeeds.
#[tokio::test]
async fn f1_removing_a_template_key_on_a_read_only_backend_completes() {
    let w = world().await;
    w.grant_tools().await;
    let t = w.seed(None, "crm", "per_user", "active").await;
    sqlx::query("INSERT INTO secret_meta (owner_user_id, key, mode, version, updated_at, updated_by) VALUES ($1, $2, 'managed', 1, now(), 'test')")
        .bind(w.alice.0).bind(t.to_string()).execute(&w.pool).await.unwrap();
    *w.writer.read_only.lock().unwrap() = true;
    let out = remove(&w, "crm").await;
    assert!(out.contains("\"removed\":true"), "{out}");
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM secret_meta WHERE owner_user_id = $1")
        .bind(w.alice.0)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

/// F1 end to end through the real `LifecycleDeleter` + a writer that answers like the file backend: the tool reports `removed`
/// (never `deleting`) and the row is gone.
#[tokio::test]
async fn f1_removing_an_own_service_via_the_real_lifecycle_on_a_read_only_backend_is_removed() {
    let w = world().await;
    w.grant_tools().await;
    let id = w.seed(Some(w.alice.0), "mine", "per_user", "active").await;
    let deleter: Arc<dyn ServiceDeleter> = Arc::new(LifecycleDeleter::new(LifecycleDeps {
        pool: w.pool.clone(),
        writer: Arc::new(FakeSecretWriter::read_only()),
    }));
    let out = {
        let call = call_id();
        let llm = Arc::new(FakeLlm::scripted(vec![
            tool_call(
                &call,
                "kubeclaw/service_remove",
                serde_json::json!({"name": "mine"}),
            ),
            done(),
        ]));
        let ctx = Arc::new(UserServicesCtx::new(
            w.pool.clone(),
            Arc::new(kubeclaw_policy::SqlPolicyEngine::new(w.pool.clone())),
            Some(policy(5)),
            Arc::new(
                kubeclaw_broker::Catalog::from_json(&serde_json::json!({"entries": []})).unwrap(),
            ),
            w.writer.clone(),
            deleter,
            BackendKind::Kubernetes,
        ));
        let d = deps(
            &w.pool,
            llm.clone(),
            vec![Arc::new(ServiceRemoveBuiltin::new(ctx))],
        );
        run(&d, w.tc(true).await).await;
        result_text(&llm.requests()[1], &call)
    };
    assert!(out.contains("\"removed\":true"), "{out}");
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM service WHERE id = $1")
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

// ---- weakly authenticated channels: the service tools that change a user's services or keys follow the `/secret` rule ----

impl World {
    /// Moves the channel's scheme and gives the matching cap role the tool grants, so that only the secret grant decides.
    async fn weak_channel(&self, scheme: &str) -> &'static str {
        let cap = if scheme == "none" { "unverified-ceiling" } else { "attested-ceiling" };
        sqlx::query("UPDATE channel_manifest SET verification = $1 WHERE type = 'test-channel'")
            .bind(scheme)
            .execute(&self.pool)
            .await
            .unwrap();
        for t in ["service_add", "service_remove"] {
            self.cap_grant(cap, &format!("tool:kubeclaw/{t}")).await;
        }
        for r in ["services:create_own", "services:propose"] {
            self.cap_grant(cap, r).await;
        }
        cap
    }
    async fn cap_grant(&self, cap: &str, resource: &str) {
        sqlx::query("INSERT INTO role_permission (role_id, verb, resource) SELECT id, 'invoke', $2 FROM role WHERE name = $1")
            .bind(cap)
            .bind(resource)
            .execute(&self.pool)
            .await
            .unwrap();
    }
    async fn deny_rows(&self, resource: &str) -> Vec<String> {
        sqlx::query_scalar("SELECT reason FROM authz_audit WHERE resource = $1 AND verdict = 'deny' ORDER BY id")
            .bind(resource)
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }
}

const WEAK_SCHEMES: [&str; 2] = ["none", "adapter_attested"];
const CHANNEL_REFUSAL: &str = "Keys cannot be set from this channel.";

#[tokio::test]
async fn on_a_weak_channel_without_the_secret_grant_service_remove_and_add_are_refused() {
    for scheme in WEAK_SCHEMES {
        let w = world().await;
        w.grant_tools().await;
        w.grant(&w.alice, "services:create_own").await;
        w.weak_channel(scheme).await;
        let own = w.seed(Some(w.alice.0), "mine", "per_user", "active").await;
        let out = remove(&w, "mine").await;
        assert!(out.contains(CHANNEL_REFUSAL), "{scheme}: {out}");
        assert!(w.deleter.removed.lock().unwrap().is_empty(), "{scheme}: nothing deleted");
        assert_eq!(w.count(w.alice.0).await, 1, "{scheme}");
        let _ = own;
        let out = add(&w, w.ctx(Some(policy(5)), &[]), true, add_args("evil")).await;
        assert!(out.contains(CHANNEL_REFUSAL), "{scheme}: {out}");
        assert_eq!(w.count(w.alice.0).await, 1, "{scheme}: nothing added");
        // One deny row per refused call, in the shape of the `/secret` gate.
        for res in ["service:remove", "service:add"] {
            assert_eq!(
                w.deny_rows(res).await,
                vec!["refused;reason=channel_not_verified".to_string()],
                "{scheme} {res}"
            );
        }
    }
}

#[tokio::test]
async fn on_a_weak_channel_one_half_of_the_secret_grant_is_not_enough() {
    let w = world().await;
    w.grant_tools().await;
    w.grant(&w.alice, "services:create_own").await;
    let cap = w.weak_channel("adapter_attested").await;
    w.seed(Some(w.alice.0), "mine", "per_user", "active").await;
    // The instance role holds it (via `grant`), the cap role does not.
    w.grant(&w.alice, "secret:user").await;
    let out = remove(&w, "mine").await;
    assert!(out.contains(CHANNEL_REFUSAL), "{out}");
    assert_eq!(w.count(w.alice.0).await, 1);
    // Now both halves.
    w.cap_grant(cap, "secret:user").await;
    let out = remove(&w, "mine").await;
    assert!(out.contains("\"removed\":true"), "{out}");
    let out = add(&w, w.ctx(Some(policy(5)), &[]), true, add_args("again")).await;
    assert!(out.contains("\"name\":\"again\""), "{out}");
}

/// Real authorization, but no ceiling report (the trait default, `Unsupported`).
struct NoCeiling(kubeclaw_policy::SqlPolicyEngine);
#[async_trait::async_trait]
impl kubeclaw_policy::PolicyEngine for NoCeiling {
    async fn authorize(
        &self,
        req: &kubeclaw_policy::AuthzRequest,
    ) -> anyhow::Result<kubeclaw_policy::Decision> {
        self.0.authorize(req).await
    }
    async fn effective_grants(
        &self,
        p: PrincipalId,
    ) -> anyhow::Result<kubeclaw_policy::PermissionSet> {
        self.0.effective_grants(p).await
    }
}

#[tokio::test]
async fn on_a_weak_channel_a_failed_ceiling_read_refuses() {
    let w = world().await;
    w.grant_tools().await;
    w.grant(&w.alice, "secret:user").await;
    let cap = w.weak_channel("none").await;
    w.cap_grant(cap, "secret:user").await;
    w.seed(Some(w.alice.0), "mine", "per_user", "active").await;
    let c = Arc::new(UserServicesCtx::new(
        w.pool.clone(),
        Arc::new(NoCeiling(kubeclaw_policy::SqlPolicyEngine::new(w.pool.clone()))),
        Some(policy(5)),
        Arc::new(kubeclaw_broker::Catalog::from_json(&serde_json::json!({"entries": []})).unwrap()),
        w.writer.clone(),
        w.deleter.clone(),
        BackendKind::Kubernetes,
    ));
    let id = call_id();
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call(&id, "kubeclaw/service_remove", serde_json::json!({"name": "mine"})),
        done(),
    ]));
    let d = deps(&w.pool, llm.clone(), vec![Arc::new(ServiceRemoveBuiltin::new(c))]);
    run(&d, w.tc(true).await).await;
    let out = result_text(&llm.requests()[1], &id);
    assert!(out.contains("temporarily unavailable"), "{out}");
    assert!(w.deleter.removed.lock().unwrap().is_empty());
    assert_eq!(w.count(w.alice.0).await, 1);
}

#[tokio::test]
async fn on_a_verified_channel_the_service_tools_need_no_secret_grant() {
    let w = world().await;
    w.grant_tools().await;
    w.grant(&w.alice, "services:create_own").await;
    w.seed(Some(w.alice.0), "mine", "per_user", "active").await;
    let out = remove(&w, "mine").await;
    assert!(out.contains("\"removed\":true"), "{out}");
    let out = add(&w, w.ctx(Some(policy(5)), &[]), true, add_args("fresh")).await;
    assert!(out.contains("\"name\":\"fresh\""), "{out}");
    assert!(w.deny_rows("service:remove").await.is_empty());
}

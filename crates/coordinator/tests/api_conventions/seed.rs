//! The rows the convention checks need: at least three of every collection, and every optional instant of every view set (a revoked
//! key, a decided approval, an ended and delivered task, a cancelled schedule, ...). Built through the real routes where a route
//! creates the object, through the store and SQL where only the runtime does.

use super::*;
use kubeclaw_coordinator::turn::control::{Admission, Entered, Owner, SlotGuard, SlotKey};
use kubeclaw_store::access_grant::Scope;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};

/// What a collection must hold after [`seed`] (a route that answers fewer rows fails the paging walk).
pub(super) const MIN_ROWS: &[(&str, usize)] = &[
    ("/v1/audit", 3),
    ("/v1/api-keys", 3),
    ("/admin/users", 5),
    ("/admin/identities", 3),
    ("/admin/access-grants", 3),
    ("/admin/roles", 3),
    ("/admin/bindings", 3),
    ("/admin/groups", 3),
    ("/admin/groups/:name/members", 3),
    ("/admin/registry/tools", 3),
    ("/admin/registry/capabilities", 3),
    ("/admin/registry/channels", 2),
    ("/admin/sandboxes", 3),
    ("/admin/tool-output-rules", 3),
    ("/admin/secrets", 3),
    ("/admin/services", 3),
    ("/admin/channel-instances", 3),
    ("/admin/schedules", 3),
    ("/admin/tasks", 3),
    ("/admin/turns", 3),
    ("/admin/agent-profiles", 3),
    ("/admin/agent-runs", 3),
    ("/admin/approvals", 3),
    ("/admin/audit/authz", 3),
    ("/admin/egress-events", 3),
    ("/admin/usage/calls", 3),
    ("/admin/usage/budgets", 3),
    ("/admin/quota", 3),
    ("/admin/conversations", 3),
    ("/admin/volumes", 1),
    ("/admin/volumes/:name/instances", 3),
    ("/admin/users/:username/api-keys", 3),
    ("/v1/access-grants", 3),
    ("/v1/approvals", 3),
    ("/v1/notice-grants", 3),
    ("/v1/exports", 3),
    ("/admin/exports", 3),
    ("/v1/activity/turns", 1),
    ("/v1/agent-runs", 3),
    ("/v1/tool-calls", 2),
    ("/v1/tools", 3),
    ("/v1/agent-profiles", 3),
    ("/v1/delegated/users", 3),
    ("/v1/delegated/approvals", 3),
    ("/v1/delegated/activity/turns", 3),
    ("/v1/delegated/runs", 3),
    ("/v1/delegated/audit", 3),
];

/// The live turn slots held for the whole test (dropping one ends the turn).
pub(super) struct Held(#[allow(dead_code)] Vec<SlotGuard>);

impl World {
    async fn call(
        &self,
        method: &str,
        path: &str,
        token: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let m = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
        let mut req = self
            .aw
            .w
            .http
            .request(m, format!("{}{path}", self.base))
            .bearer_auth(token);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    /// A creating request that must succeed.
    async fn make(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let (status, v) = self.call(method, path, &self.root, body).await;
        assert!(
            status == 200 || status == 201 || status == 204,
            "seed {method} {path}: {status} {v}"
        );
        v
    }
}

fn named(body: &str, from: &str, to: &str) -> Value {
    serde_json::from_str(&body.replace(from, to)).unwrap()
}

/// Every collection with three rows, every optional instant set. Returns the live turn slots, which the caller keeps alive.
pub(super) async fn seed(w: &World) -> Held {
    let pool = &w.aw.w.pool;
    let alice = w.aw.w.alice;
    configuration(w).await;
    people_and_keys(w).await;
    runtime_rows(w, alice).await;
    sqlx::query("UPDATE agent_run SET status = 'completed', started_at = now(), ended_at = now(), lease_until = now() WHERE id = (SELECT id FROM agent_run ORDER BY created_at LIMIT 1)")
        .execute(pool)
        .await
        .unwrap();
    usage_and_volumes(w).await;
    exports(w, alice).await;
    Held(live_turns(w, alice))
}

/// The export service of the world: the in-memory bucket (the convention checks read metadata and error answers, not bytes).
pub(super) fn exports_service() -> std::sync::Arc<kubeclaw_coordinator::export::Exports> {
    use kubeclaw_coordinator::export::{memory::MemoryStore, ExportConfig, Exports};
    let config = ExportConfig {
        endpoint: "http://garage:3900".into(),
        region: "garage".into(),
        bucket: "exports".into(),
        prefix: "pre".into(),
        access_key_id: "key".into(),
        secret_access_key: "secret".into(),
        file_max_bytes: 1 << 30,
        task_max_bytes: 1 << 30,
        principal_max_bytes: 0,
        total_max_bytes: 0,
        retain: std::time::Duration::from_secs(7200),
    };
    Exports::new(config, std::sync::Arc::new(MemoryStore::new()))
}

/// Three committed exports of alice's live turns.
async fn exports(w: &World, alice: PrincipalId) {
    use kubeclaw_store::run_export::{self, Anchor, ExportCaps, NewExport, Reserved};
    let pool = &w.aw.w.pool;
    for i in 0..3 {
        let (id, turn) = (Uuid::new_v4(), format!("t-seed-{i}"));
        let anchor = Anchor::Turn(turn.clone());
        let key = format!("pre/turn/{turn}/{id}");
        let new = NewExport {
            id,
            anchor: &anchor,
            principal: alice.0,
            conversation_id: None,
            run_id: None,
            sandbox: "sbx-1",
            path: &format!("f{i}.txt"),
            size: 1,
            object_key: &key,
        };
        let caps = ExportCaps {
            anchor_bytes: 1 << 20,
            principal_bytes: 0,
            total_bytes: 0,
        };
        let reserved = run_export::reserve(pool, &new, caps).await.unwrap();
        assert!(matches!(reserved, Reserved::Ok { .. }));
        assert!(run_export::commit(pool, id, &[7u8; 32]).await.unwrap());
    }
}

async fn configuration(w: &World) {
    for n in ["s1", "s2", "s3"] {
        w.make(
            "PUT",
            &format!("/admin/registry/tools/{n}"),
            Some(named(
                TOOL_BODY,
                r#""name":"zz""#,
                &format!(r#""name":"{n}""#),
            )),
        )
        .await;
        w.make(
            "PUT",
            &format!("/admin/registry/capabilities/{n}"),
            Some(named(
                CAPABILITY_BODY,
                r#""name":"zz""#,
                &format!(r#""name":"{n}""#),
            )),
        )
        .await;
        w.make(
            "PUT",
            &format!("/admin/sandboxes/{n}"),
            Some(named(
                SANDBOX_BODY,
                r#""name":"zz""#,
                &format!(r#""name":"{n}""#),
            )),
        )
        .await;
        w.make(
            "PUT",
            &format!("/admin/tool-output-rules/{n}"),
            Some(named(
                RULE_BODY,
                r#""name":"zz""#,
                &format!(r#""name":"{n}""#),
            )),
        )
        .await;
        w.make(
            "PUT",
            &format!("/admin/agent-profiles/{n}"),
            Some(serde_json::from_str(PROFILE_BODY).unwrap()),
        )
        .await;
        w.make(
            "PUT",
            &format!("/admin/roles/{n}"),
            Some(json!({"permissions": [{"verb": "read", "resource": "admin:users"}]})),
        )
        .await;
        w.make("POST", "/admin/groups", Some(json!({"name": n})))
            .await;
        w.make(
            "POST",
            "/admin/bindings",
            Some(json!({"role": n, "subject_kind": "user", "subject": "alice"})),
        )
        .await;
    }
    for n in ["s1", "s2"] {
        w.make(
            "PUT",
            &format!("/admin/registry/channels/{n}"),
            Some(named(
                CHANNEL_BODY,
                r#""type":"zz""#,
                &format!(r#""type":"{n}""#),
            )),
        )
        .await;
    }
    // The collections that sit under the name `zz`, which the route table's path template uses.
    w.make("POST", "/admin/groups", Some(json!({"name": "zz"})))
        .await;
    for u in ["alice", "bob", "carol"] {
        w.make("PUT", &format!("/admin/groups/zz/members/{u}"), None)
            .await;
        w.make("PUT", "/admin/quota", Some(json!({"subject": {"user": u}, "kind": "llm_call", "capacity": 10.0, "refill_per_second": 1.0}))).await;
        w.make(
            "PUT",
            "/admin/usage/budgets",
            Some(
                json!({"subject": {"user": u}, "metric": "tokens", "period": "day", "limit": 100}),
            ),
        )
        .await;
    }
    w.make(
        "PUT",
        "/admin/volumes/zz",
        Some(serde_json::from_str(VOLUME_BODY).unwrap()),
    )
    .await;
    for n in ["s1", "s2", "s3"] {
        common::insert_channel(&w.aw.w.pool, &format!("inst-{n}")).await;
        common::seed_shared_secret(&w.aw.w.pool, n).await;
        common::seed_service(
            &w.aw.w.pool,
            &common::SeedService {
                id: Uuid::new_v4(),
                name: n,
                owner: None,
                scope: "shared",
                status: "active",
                shared_secret: Some("x"),
            },
        )
        .await;
    }
}

async fn people_and_keys(w: &World) {
    let alice = w.aw.w.token.clone();
    for n in ["s1", "s2", "s3"] {
        w.make(
            "POST",
            "/admin/identities",
            Some(json!({"provider": "channel:chan-1", "subject": n, "username": "alice"})),
        )
        .await;
    }
    // Three keys each of alice and of root: one used, one revoked, one with an expiry.
    for token in [alice, w.root.clone()] {
        let mut keys = Vec::new();
        for n in ["k1", "k2", "k3"] {
            let (s, v) = w
                .call(
                    "POST",
                    "/v1/api-keys",
                    &token,
                    Some(json!({"name": n, "expires_in_secs": 3600})),
                )
                .await;
            assert_eq!(s, 201, "{v}");
            keys.push((
                v["id"].as_str().unwrap().to_string(),
                v["key"].as_str().unwrap().to_string(),
            ));
        }
        let (s, _) = w.call("GET", "/v1/session", &keys[0].1, None).await;
        assert_eq!(s, 200);
        let (s, _) = w
            .call(
                "DELETE",
                &format!("/v1/api-keys/{}", keys[1].0),
                &token,
                None,
            )
            .await;
        assert_eq!(s, 204);
    }
    // A grant onto alice that was revoked (her own `/v1/access-grants` shows `revoked_at`).
    add(&w.aw, "erin").await;
    let all = [Scope::ApprovalsRead];
    let pool = &w.aw.w.pool;
    let revoked = dh::grant(pool, "erin", "alice", &all, "root").await;
    dh::revoke(pool, revoked, "root").await;
}

async fn runtime_rows(w: &World, alice: PrincipalId) {
    let pool = &w.aw.w.pool;
    for (i, who) in ["alice", "bob", "carol"].iter().enumerate() {
        let owner = dh::uid(pool, who).await;
        sqlx::query("INSERT INTO conversation (channel_instance_id, conversation_ref, owner_principal) VALUES ('chan-1', $1, $2)")
            .bind(format!("seed-conv-{i}"))
            .bind(owner)
            .execute(pool)
            .await
            .unwrap();
    }
    // Three notice grants of alice (the store call the `/notices on` command uses).
    for cap in ["seed_cap_a", "seed_cap_b", "seed_cap_c"] {
        kubeclaw_store::notice_grant::grant(pool, alice.0, cap, "chan-1", "seed-conv-0")
            .await
            .unwrap();
    }
    common::running_task(pool, alice, "seed-t1", "e1").await;
    common::running_task(pool, alice, "seed-t2", "e2").await;
    common::completed_task(
        pool,
        alice,
        "seed-t3",
        "e3",
        json!([{"type": "text", "text": "done"}]),
        false,
    )
    .await;
    sqlx::query(
        "UPDATE task SET delivered_at = now(), result_pruned_at = now() WHERE external_id = 'e3'",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE task SET progress_note = 'half way', progress_at = now() WHERE external_id = 'e1'",
    )
    .execute(pool)
    .await
    .unwrap();
    for i in 0..3 {
        let (p, _, id) = common::due_schedule_fixture_with(
            pool,
            kubeclaw_store::schedule::Trigger::Cron("0 0 9 * * *".into()),
        )
        .await;
        if i == 2 {
            kubeclaw_store::schedule::admin_cancel_schedule(pool, id, p)
                .await
                .unwrap();
        }
    }
    dh::park_run_rows(pool, "alice", "run3").await;
    // A progress note on the task of every agent run that has one (an operator run view shows it).
    sqlx::query("UPDATE task SET progress_note = 'working', progress_at = now() WHERE id IN (SELECT task_id FROM agent_run WHERE task_id IS NOT NULL)")
        .execute(pool)
        .await
        .unwrap();
    // Two tool calls of alice: API runs under the reserved profile, with a direct task.
    for n in ["tc1", "tc2"] {
        let (run, _) = dh::park_run_rows(pool, "alice", n).await;
        if n == "tc2" {
            sqlx::query("UPDATE agent_run SET status = 'completed', started_at = now(), ended_at = now(), parked_call = NULL WHERE id = $1")
                .bind(run)
                .execute(pool)
                .await
                .unwrap();
        } else {
            sqlx::query("UPDATE agent_run SET started_at = now() WHERE id = $1")
                .bind(run)
                .execute(pool)
                .await
                .unwrap();
        }
        sqlx::query("UPDATE agent_run SET profile = $2, task_text = $3 WHERE id = $1")
            .bind(run)
            .bind(kubeclaw_store::agent_run::TOOL_CALL_PROFILE)
            .bind(kubeclaw_coordinator::llm::direct::direct_task(
                "mail__send",
                &json!({"to": n}),
            ))
            .execute(pool)
            .await
            .unwrap();
    }
}

async fn usage_and_volumes(w: &World) {
    let pool = &w.aw.w.pool;
    let alice = dh::uid(pool, "alice").await;
    for (i, model) in ["m1", "m2", "m3"].iter().enumerate() {
        kubeclaw_store::usage::record_at(
            pool,
            &kubeclaw_store::usage::Row {
                principal: alice,
                channel_instance_id: Some("chan-1".into()),
                conversation_id: None,
                turn_id: None,
                agent_run_id: None,
                source: kubeclaw_store::usage::Source::Turn,
                via: None,
                model: model.to_string(),
                input_tokens: 10,
                cache_creation_tokens: 0,
                cache_read_tokens: 0,
                output_tokens: 5,
                cost_microusd: Some(100),
            },
            Some(chrono::Utc::now() - chrono::Duration::minutes(i as i64)),
        )
        .await
        .unwrap();
    }
    for who in ["alice", "bob", "carol"] {
        let owner = dh::uid(pool, who).await;
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO managed_volume (id, class, scope, principal, pvc_name, size_mib, state) VALUES ($1, 'zz', 'principal', $2, $3, 64, 'ready')",
        )
        .bind(id)
        .bind(owner)
        .bind(kubeclaw_store::volume::pvc_name(id))
        .execute(pool)
        .await
        .unwrap();
    }
    for (i, who) in ["alice", "bob", "carol"].into_iter().enumerate() {
        let owner = dh::uid(pool, who).await;
        sqlx::query(
            "INSERT INTO egress_event (source, scope, entry, dest, reason, principal, count, first_seen, last_seen) \
             VALUES ('broker', $1, 'web', $2, 'deny_list', $3, 2, now(), now())",
        )
        .bind(format!("principal:{owner}"))
        .bind(format!("host{i}.example:443"))
        .bind(owner)
        .execute(pool)
        .await
        .unwrap();
    }
}

fn live_turns(w: &World, alice: PrincipalId) -> Vec<SlotGuard> {
    (0..3)
        .map(|i| {
            let adm = Admission {
                turn_id: Uuid::new_v4().to_string(),
                owner: Owner::new(alice, ""),
                idempotency_key: None,
            };
            match w
                .aw
                .w
                .deps
                .turn_control
                .enter(SlotKey::new("chan-1", &format!("seed-live-{i}")), adm)
            {
                Entered::Running(g) => g,
                _ => panic!("an idle slot"),
            }
        })
        .collect()
}

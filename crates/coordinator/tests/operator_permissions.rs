//! The operator's answers about authorization (API programme cycle F, F-06): `GET /admin/users/:username/effective-permissions` and
//! `POST /admin/authz/check` on a real admin listener and the real SQL policy engine.
//!
//! Pinned: the `(verb, resource)` set of the report equals the engine's `effective_grants`; the provenance (direct role, group role,
//! both, wildcard, superuser); the ceiling intersection is the engine's; the delegated and key sections; the access class (the roles read
//! alone is not enough); and that the dry run agrees with the real `authorize` over a matrix while writing no audit row for the subject
//! and spending no quota.

mod common;

use common::approvals_world::{seed_password, PASSWORD};
use common::delegated_http as dh;
use common::{grant_role, http_login, insert_channel, insert_user, spawn_admin_server_tuned};
use kubeclaw_coordinator::admin::AdminState;
use kubeclaw_coordinator::turn::control::TurnControl;
use kubeclaw_policy::{AuthzRequest, Decision, PolicyEngine, ResourceRef, SqlPolicyEngine, Verb};
use kubeclaw_store::access_grant::Scope;
use kubeclaw_store::api_key::{self, CreateOutcome};
use kubeclaw_store::{ChannelInstanceId, PrincipalId};
use reqwest::Method;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::{BTreeSet, HashMap};
use std::time::Duration;
use uuid::Uuid;

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    addr: std::net::SocketAddr,
    http: reqwest::Client,
    tokens: HashMap<&'static str, String>,
    ids: HashMap<&'static str, PrincipalId>,
}

async fn role(pool: &PgPool, name: &str, perms: &[(&str, &str)]) {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(id)
        .bind(name)
        .execute(pool)
        .await
        .unwrap();
    for (verb, resource) in perms {
        sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, $2, $3)")
            .bind(id)
            .bind(verb)
            .bind(resource)
            .execute(pool)
            .await
            .unwrap();
    }
}

async fn bind(pool: &PgPool, role: &str, kind: &str, subject: &str) {
    sqlx::query("INSERT INTO role_binding (role_id, subject_kind, subject_id) SELECT id, $2, $3 FROM role WHERE name = $1")
        .bind(role)
        .bind(kind)
        .bind(subject)
        .execute(pool)
        .await
        .unwrap();
}

async fn world() -> W {
    world_tuned(|s| s).await
}

async fn world_tuned(tune: impl FnOnce(AdminState) -> AdminState + Send + 'static) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let mut ids = HashMap::new();
    for u in [
        "root",
        "reader",
        "rolesonly",
        "nogroups",
        "usersonly",
        "alice",
        "wild",
        "off",
        "nobody",
        "carol",
    ] {
        let id = insert_user(&pool, u).await;
        seed_password(&pool, id).await;
        ids.insert(u, id);
    }
    let uid = |u: &str| ids[u].0.to_string();
    grant_role(&pool, "user", &uid("root"), "admin", "admin:*").await;
    for (who, resources) in [
        (
            "reader",
            vec![
                "admin:roles",
                "admin:users",
                "admin:groups",
                "admin:channel_instances",
                "admin:channels",
            ],
        ),
        ("rolesonly", vec!["admin:roles"]),
        ("nogroups", vec!["admin:roles", "admin:users"]),
        ("usersonly", vec!["admin:users"]),
    ] {
        for r in resources {
            grant_role(&pool, "user", &uid(who), "read", r).await;
        }
    }
    // alice: a direct role and a group role that both carry invoke tool:a; the group adds tool:g; the direct one a wildcard-free read.
    role(
        &pool,
        "direct",
        &[("invoke", "tool:a"), ("read", "admin:users")],
    )
    .await;
    bind(&pool, "direct", "user", &uid("alice")).await;
    let group = Uuid::new_v4();
    sqlx::query(r#"INSERT INTO "group" (id, name) VALUES ($1, 'ops')"#)
        .bind(group)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO group_member (group_id, user_id) VALUES ($1, $2)")
        .bind(group)
        .bind(ids["alice"].0)
        .execute(&pool)
        .await
        .unwrap();
    role(
        &pool,
        "viagroup",
        &[("invoke", "tool:a"), ("invoke", "tool:g")],
    )
    .await;
    bind(&pool, "viagroup", "group", &group.to_string()).await;
    role(
        &pool,
        "wild",
        &[("invoke", "tool:*"), ("invoke", "capability:c")],
    )
    .await;
    bind(&pool, "wild", "user", &uid("wild")).await;
    role(&pool, "offrole", &[("invoke", "tool:a")]).await;
    bind(&pool, "offrole", "user", &uid("off")).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(ids["off"].0)
        .execute(&pool)
        .await
        .unwrap();

    // Channels: a verified instance whose ceiling allows tool:a only; an unverified one with a wide ceiling (the cap empties it).
    insert_channel(&pool, "chan-ok").await;
    sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification) VALUES ('unv', 'ghcr.io/kubeclaw/unv@sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc', 'brokered', 'none')").execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config) VALUES ('chan-unv', 'unv', '{}'::jsonb)",
    )
    .execute(&pool)
    .await
    .unwrap();
    role(
        &pool,
        "ceil-a",
        &[("invoke", "tool:a"), ("read", "admin:users")],
    )
    .await;
    bind(&pool, "ceil-a", "channel_instance", "chan-ok").await;
    role(&pool, "ceil-wide", &[("invoke", "tool:*")]).await;
    bind(&pool, "ceil-wide", "channel_instance", "chan-unv").await;

    let addr = spawn_admin_server_tuned(
        pool.clone(),
        std::sync::Arc::new(TurnControl::new(Duration::from_secs(60))),
        tune,
    )
    .await;
    let mut tokens = HashMap::new();
    for u in ["root", "reader", "rolesonly", "nogroups", "usersonly"] {
        tokens.insert(u, http_login(addr, u, PASSWORD).await);
    }
    W {
        pool,
        _g: g,
        addr,
        http: reqwest::Client::new(),
        tokens,
        ids,
    }
}

struct Resp {
    status: u16,
    body: Value,
}

async fn send(w: &W, who: &str, method: Method, path: &str, body: Option<Value>) -> Resp {
    let mut req = w
        .http
        .request(method, format!("http://{}{path}", w.addr))
        .bearer_auth(&w.tokens[who]);
    if let Some(b) = body {
        req = req.json(&b);
    }
    let r = req.send().await.unwrap();
    let status = r.status().as_u16();
    Resp {
        status,
        body: serde_json::from_slice(&r.bytes().await.unwrap()).unwrap_or(Value::Null),
    }
}

async fn report(w: &W, who: &str, user: &str, query: &str) -> Resp {
    send(
        w,
        who,
        Method::GET,
        &format!("/admin/users/{user}/effective-permissions{query}"),
        None,
    )
    .await
}

fn grants_of(v: &Value, key: &str) -> BTreeSet<(String, String)> {
    v[key]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| {
            (
                g["verb"].as_str().unwrap().to_string(),
                g["resource"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn verb_of(s: &str) -> Verb {
    match s {
        "invoke" => Verb::Invoke,
        "read" => Verb::Read,
        _ => Verb::Admin,
    }
}

async fn engine_set(w: &W, user: &str) -> BTreeSet<(String, String)> {
    let set = SqlPolicyEngine::new(w.pool.clone())
        .effective_grants(w.ids[user])
        .await
        .unwrap();
    set.0
        .iter()
        .map(|g| (format!("{:?}", g.verb).to_lowercase(), g.resource.0.clone()))
        .collect()
}

fn via_of<'a>(
    v: &'a Value,
    verb: &str,
    resource: &str,
) -> Vec<(&'a str, &'a str, Option<&'a str>)> {
    let g = v["permissions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["verb"] == verb && g["resource"] == resource)
        .unwrap_or_else(|| panic!("{verb} {resource} missing: {v}"));
    g["via"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["role"].as_str().unwrap(),
                s["subject_kind"].as_str().unwrap(),
                s["group"].as_str(),
            )
        })
        .collect()
}

// ------------------------------------------------------------------------------------------------ effective permissions

#[tokio::test]
async fn the_report_equals_the_engines_set_and_names_where_each_grant_comes_from() {
    let w = world().await;
    for user in ["alice", "wild", "root", "nobody"] {
        let r = report(&w, "reader", user, "").await;
        assert_eq!(r.status, 200, "{}", r.body);
        assert_eq!(
            grants_of(&r.body, "permissions"),
            engine_set(&w, user).await,
            "{user}"
        );
        assert_eq!(r.body["status"], "active");
        assert_eq!(r.body["user"]["username"], user);
    }
    // Both: tool:a comes from the direct role and from the group role; tool:g only from the group; read admin:users only directly.
    let r = report(&w, "reader", "alice", "").await.body;
    assert_eq!(
        via_of(&r, "invoke", "tool:a"),
        [("direct", "user", None), ("viagroup", "group", Some("ops"))]
    );
    assert_eq!(
        via_of(&r, "invoke", "tool:g"),
        [("viagroup", "group", Some("ops"))]
    );
    assert_eq!(
        via_of(&r, "read", "admin:users"),
        [("direct", "user", None)]
    );
    assert_eq!(
        r["is_operator"], true,
        "read admin:users is an admin resource grant"
    );
    // A wildcard stays a wildcard entry.
    let r = report(&w, "reader", "wild", "").await.body;
    assert_eq!(via_of(&r, "invoke", "tool:*"), [("wild", "user", None)]);
    assert_eq!(r["is_operator"], false);
    // The superuser grant.
    let r = report(&w, "reader", "root", "").await.body;
    assert_eq!(r["permissions"].as_array().unwrap().len(), 1);
    assert_eq!(r["permissions"][0]["resource"], "admin:*");
    assert_eq!(r["is_operator"], true);
    // A user with nothing: empty, still a full report.
    let r = report(&w, "reader", "nobody", "").await.body;
    assert_eq!(
        (r["permissions"].clone(), r["is_operator"].clone()),
        (json!([]), json!(false))
    );
}

#[tokio::test]
async fn a_disabled_user_has_no_effective_permissions_though_roles_remain() {
    let w = world().await;
    assert!(
        !engine_set(&w, "off").await.is_empty(),
        "the nominal grants remain"
    );
    let r = report(&w, "reader", "off", "").await;
    assert_eq!(r.status, 200);
    assert_eq!(
        (
            r.body["status"].clone(),
            r.body["permissions"].clone(),
            r.body["is_operator"].clone()
        ),
        (json!("disabled"), json!([]), json!(false))
    );
    let r = send(
        &w,
        "reader",
        Method::POST,
        "/admin/authz/check",
        Some(json!({"user": "off", "verb": "invoke", "resource": "tool:a"})),
    )
    .await;
    assert_eq!(
        (
            r.body["allowed"].clone(),
            r.body["reason"].clone(),
            r.body["user_status"].clone()
        ),
        (json!(false), json!("user_inactive"), json!("disabled"))
    );
}

#[tokio::test]
async fn the_channel_part_is_the_engines_intersection() {
    let w = world().await;
    // alice holds tool:a, tool:g, read admin:users; the verified instance's ceiling allows tool:a and read admin:users.
    let r = report(&w, "reader", "alice", "?channel_instance=chan-ok").await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.body["ceiling"]["roles"], json!(["ceil-a"]));
    assert_eq!(r.body["ceiling"]["cap_role"], Value::Null);
    assert_eq!(
        grants_of(&r.body["ceiling"], "permissions"),
        BTreeSet::from([
            ("invoke".into(), "tool:a".into()),
            ("read".into(), "admin:users".into())
        ])
    );
    assert_eq!(
        grants_of(&r.body, "effective_on_channel"),
        BTreeSet::from([
            ("invoke".into(), "tool:a".into()),
            ("read".into(), "admin:users".into())
        ])
    );
    // The same set the engine computes: ask `authorize` about every grant alice holds and a wildcard-narrowing case.
    let engine = SqlPolicyEngine::new(w.pool.clone());
    for (verb, resource) in [
        ("invoke", "tool:a"),
        ("invoke", "tool:g"),
        ("read", "admin:users"),
    ] {
        let d = engine
            .authorize(&AuthzRequest {
                principal: w.ids["alice"],
                verb: verb_of(verb),
                resource: ResourceRef(resource.into()),
                channel: Some(ChannelInstanceId("chan-ok".into())),
                via: None,
                rationale: None,
                agent_run: None,
            })
            .await
            .unwrap();
        let listed = grants_of(&r.body, "effective_on_channel")
            .contains(&(verb.to_string(), resource.to_string()));
        assert_eq!(matches!(d, Decision::Allow), listed, "{verb} {resource}");
    }
    // A wildcard user narrows to the ceiling's concrete grant.
    let r = report(&w, "reader", "wild", "?channel_instance=chan-ok").await;
    assert_eq!(
        grants_of(&r.body, "effective_on_channel"),
        BTreeSet::from([("invoke".into(), "tool:a".into())])
    );
    // The unverified instance: its wide ceiling is emptied by the cap role.
    let r = report(&w, "reader", "wild", "?channel_instance=chan-unv").await;
    assert_eq!(r.body["ceiling"]["cap_role"], "unverified-ceiling");
    assert_eq!(r.body["ceiling"]["permissions"], json!([]));
    assert_eq!(r.body["effective_on_channel"], json!([]));
    // Without a channel both keys are null.
    let r = report(&w, "reader", "wild", "").await;
    assert_eq!(
        (
            r.body["ceiling"].clone(),
            r.body["effective_on_channel"].clone()
        ),
        (Value::Null, Value::Null)
    );
    // An unknown instance is a 404 naming the field.
    let r = report(&w, "reader", "wild", "?channel_instance=nope").await;
    assert_eq!(
        (r.status, r.body["code"].clone(), r.body["field"].clone()),
        (404, json!("not_found"), json!("channel_instance"))
    );
}

#[tokio::test]
async fn delegated_grants_and_key_counts_are_reported() {
    let w = world().await;
    let all = [Scope::ApprovalsRead];
    let active = dh::grant(&w.pool, "carol", "alice", &all, "root").await;
    let revoked = dh::grant(&w.pool, "alice", "carol", &all, "root").await;
    dh::revoke(&w.pool, revoked, "root").await;
    let alice = w.ids["alice"].0;
    for (name, approvals, scope) in [
        ("k1", false, None),
        ("k2", true, None),
        ("k3", false, Some(vec!["a".to_string()])),
    ] {
        let out = match scope {
            Some(s) => api_key::create_scoped(&w.pool, alice, name, None, &s).await,
            None => api_key::create_with_approvals(&w.pool, alice, name, None, approvals).await,
        };
        assert!(matches!(out.unwrap(), CreateOutcome::Created { .. }));
    }
    // A revoked key is not counted.
    let CreateOutcome::Created { row, .. } =
        api_key::create(&w.pool, alice, "gone", None).await.unwrap()
    else {
        panic!()
    };
    api_key::revoke(&w.pool, alice, row.id).await.unwrap();
    // The access grants are served to `read admin:access_grants` only: the reader holds users, roles and groups but not that, so the key is
    // present and null; the superuser, and the reader once it holds the read, get the section.
    let r = report(&w, "reader", "alice", "").await.body;
    assert!(r.as_object().unwrap().contains_key("delegated"));
    assert_eq!(r["delegated"], Value::Null);
    assert!(
        !r.to_string().contains("carol"),
        "no counterpart name leaks: {r}"
    );
    assert_eq!(
        r["api_keys"]["count"], 3,
        "the rest of the report is served"
    );
    let r = report(&w, "root", "alice", "").await.body;
    let twin = {
        grant_role(
            &w.pool,
            "user",
            &w.ids["reader"].0.to_string(),
            "read",
            "admin:access_grants",
        )
        .await;
        report(&w, "reader", "alice", "").await.body
    };
    assert_eq!(twin["delegated"], r["delegated"]);
    assert_eq!(
        r["api_keys"],
        json!({"count": 3, "approvals_count": 1, "tool_scoped_count": 1})
    );
    let as_target = r["delegated"]["as_target"].as_array().unwrap();
    assert_eq!(
        (
            as_target.len(),
            as_target[0]["id"].clone(),
            as_target[0]["delegate"]["username"].clone(),
            as_target[0]["active"].clone()
        ),
        (1, json!(active), json!("carol"), json!(true))
    );
    let as_delegate = r["delegated"]["as_delegate"].as_array().unwrap();
    assert_eq!(
        (
            as_delegate.len(),
            as_delegate[0]["target"]["username"].clone(),
            as_delegate[0]["active"].clone()
        ),
        (1, json!("carol"), json!(false))
    );
    assert_eq!(r["delegated"]["truncated"], false);
    // No secrets: nothing of a key but counts.
    assert!(!r.to_string().contains("kcak_"));
}

#[tokio::test]
async fn the_access_class_needs_every_read_an_operator_would_need_by_hand() {
    let w = world().await;
    // The one grant of the table entry is not enough, nor is `admin:users` alone (it must not teach role contents).
    for (who, missing) in [("rolesonly", "admin:users"), ("nogroups", "admin:groups")] {
        let r = report(&w, who, "alice", "").await;
        assert_eq!(
            (
                r.status,
                r.body["code"].clone(),
                r.body["required_permission"].clone()
            ),
            (403, json!("forbidden"), json!(missing)),
            "{who}"
        );
        let r = send(
            &w,
            who,
            Method::POST,
            "/admin/authz/check",
            Some(json!({"user": "alice", "verb": "invoke", "resource": "tool:a"})),
        )
        .await;
        assert_eq!(
            (r.status, r.body["required_permission"].clone()),
            (403, json!(missing)),
            "{who}"
        );
    }
    let r = report(&w, "usersonly", "alice", "").await;
    assert_eq!(
        (r.status, r.body["required_permission"].clone()),
        (403, json!("admin:roles"))
    );
    // The channel part needs the channel reads too: `nogroups`' twin without them.
    for (path, who) in [("?channel_instance=chan-ok", "reader")] {
        assert_eq!(report(&w, who, "alice", path).await.status, 200);
    }
    grant_role(
        &w.pool,
        "user",
        &w.ids["nogroups"].0.to_string(),
        "read",
        "admin:groups",
    )
    .await;
    let r = report(&w, "nogroups", "alice", "").await;
    assert_eq!(
        r.status, 200,
        "twin: with the three reads it is served: {}",
        r.body
    );
    let r = report(&w, "nogroups", "alice", "?channel_instance=chan-ok").await;
    assert_eq!(
        (r.status, r.body["required_permission"].clone()),
        (403, json!("admin:channel_instances"))
    );
}

#[tokio::test]
async fn validation_and_strictness_of_the_report() {
    let w = world().await;
    let r = report(&w, "reader", "nobody-here", "").await;
    assert_eq!(
        (r.status, r.body["code"].clone(), r.body["field"].clone()),
        (404, json!("not_found"), json!("username"))
    );
    let r = report(&w, "reader", "alice", "?bogus=1").await;
    assert_eq!(
        (r.status, r.body["code"].clone()),
        (400, json!("unknown_parameter"))
    );
    // Read-only: a body-less POST on the report path is a 405.
    let r = send(
        &w,
        "reader",
        Method::POST,
        "/admin/users/alice/effective-permissions",
        None,
    )
    .await;
    assert_eq!(r.status, 405);
}

// ------------------------------------------------------------------------------------------------ the dry run

async fn check(w: &W, body: Value) -> Resp {
    send(w, "reader", Method::POST, "/admin/authz/check", Some(body)).await
}

#[tokio::test]
async fn the_dry_run_agrees_with_authorize_over_a_matrix_and_writes_nothing() {
    let w = world().await;
    let engine = SqlPolicyEngine::new(w.pool.clone());
    let users = ["alice", "wild", "root", "nobody", "off"];
    let requests = [
        ("invoke", "tool:a"),
        ("invoke", "tool:g"),
        ("invoke", "tool:zzz"),
        ("read", "admin:users"),
        ("admin", "admin:users"),
        ("read", "admin:roles"),
        ("invoke", "capability:c/tool"),
        ("invoke", "credential:k"),
    ];
    let mut cases = 0;
    for user in users {
        for channel in [None, Some("chan-ok"), Some("chan-unv")] {
            for (verb, resource) in requests {
                let mut body = json!({"user": user, "verb": verb, "resource": resource});
                if let Some(c) = channel {
                    body["channel_instance"] = json!(c);
                }
                // Snapshot what a dry run must not touch.
                let subject = w.ids[user].0;
                let audit = |p: Uuid| {
                    let pool = w.pool.clone();
                    async move {
                        sqlx::query_scalar::<_, i64>(
                            "SELECT count(*) FROM authz_audit WHERE principal = $1",
                        )
                        .bind(p)
                        .fetch_one(&pool)
                        .await
                        .unwrap()
                    }
                };
                let buckets = || {
                    let pool = w.pool.clone();
                    async move {
                        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM quota_bucket")
                            .fetch_one(&pool)
                            .await
                            .unwrap()
                    }
                };
                let (before, quota_before) = (audit(subject).await, buckets().await);
                let r = check(&w, body).await;
                assert_eq!(
                    r.status, 200,
                    "{user} {channel:?} {verb} {resource}: {}",
                    r.body
                );
                assert_eq!(
                    audit(subject).await,
                    before,
                    "the dry run writes no audit row for the subject"
                );
                assert_eq!(buckets().await, quota_before, "the dry run spends no quota");
                let real = engine
                    .authorize(&AuthzRequest {
                        principal: w.ids[user],
                        verb: verb_of(verb),
                        resource: ResourceRef(resource.into()),
                        channel: channel.map(|c| ChannelInstanceId(c.into())),
                        via: None,
                        rationale: None,
                        agent_run: None,
                    })
                    .await
                    .unwrap();
                assert_eq!(
                    r.body["allowed"],
                    matches!(real, Decision::Allow),
                    "{user} {channel:?} {verb} {resource}: {}",
                    r.body
                );
                // The reason code matches the real audit row's text.
                let reason: String = sqlx::query_scalar(
                    "SELECT reason FROM authz_audit WHERE principal = $1 ORDER BY id DESC LIMIT 1",
                )
                .bind(subject)
                .fetch_one(&w.pool)
                .await
                .unwrap();
                let code = r.body["reason"].as_str().unwrap();
                match code {
                    "allowed" => assert!(reason.starts_with("principal has an effective grant")),
                    "no_grant" => assert!(reason.starts_with("principal has no grant")),
                    "user_inactive" => assert!(reason.contains("disabled or does not exist")),
                    "ceiling_denied" => {
                        assert!(reason.starts_with("channel ceiling does not permit"))
                    }
                    "cap_denied" => assert!(reason.contains("unverified-ceiling")),
                    other => panic!("unknown reason {other}"),
                }
                // `matched` is present exactly when the user holds a covering grant; its sources name a role.
                if let Some(m) = r.body["matched"].as_object() {
                    assert!(
                        !m["via"].as_array().unwrap().is_empty() || user == "off",
                        "{}",
                        r.body
                    );
                }
                cases += 1;
            }
        }
    }
    assert_eq!(cases, 120);
}

#[tokio::test]
async fn the_dry_run_explains_a_decision_and_validates_its_input() {
    let w = world().await;
    // alice holds tool:a through two roles; the verified instance allows it.
    let r = check(&w, json!({"user": "alice", "verb": "invoke", "resource": "tool:a", "channel_instance": "chan-ok"})).await.body;
    assert_eq!(
        (r["allowed"].clone(), r["reason"].clone()),
        (json!(true), json!("allowed"))
    );
    assert_eq!(r["matched"]["resource"], "tool:a");
    assert_eq!(r["matched"]["via"].as_array().unwrap().len(), 2);
    assert_eq!(
        r["ceiling"],
        json!({"roles": ["ceil-a"], "cap_role": null, "allowed": true})
    );
    // Held by the user, stopped by the channel: matched stays, the ceiling says no.
    let r = check(&w, json!({"user": "alice", "verb": "invoke", "resource": "tool:g", "channel_instance": "chan-ok"})).await.body;
    assert_eq!(
        (
            r["allowed"].clone(),
            r["reason"].clone(),
            r["matched"]["resource"].clone(),
            r["ceiling"]["allowed"].clone()
        ),
        (
            json!(false),
            json!("ceiling_denied"),
            json!("tool:g"),
            json!(false)
        )
    );
    // The cap removes what the wide ceiling would give.
    let r = check(&w, json!({"user": "wild", "verb": "invoke", "resource": "tool:a", "channel_instance": "chan-unv"})).await.body;
    assert_eq!(
        (r["reason"].clone(), r["ceiling"]["cap_role"].clone()),
        (json!("cap_denied"), json!("unverified-ceiling"))
    );
    // Without a grant: no match, no ceiling.
    let r = check(
        &w,
        json!({"user": "nobody", "verb": "invoke", "resource": "tool:a"}),
    )
    .await
    .body;
    assert_eq!(
        (
            r["reason"].clone(),
            r["matched"].clone(),
            r["ceiling"].clone(),
            r["user_status"].clone()
        ),
        (json!("no_grant"), Value::Null, Value::Null, json!("active"))
    );
    // Hierarchy: the superuser grant covers read on any admin resource, not invoke.
    assert_eq!(
        check(
            &w,
            json!({"user": "root", "verb": "read", "resource": "admin:audit"})
        )
        .await
        .body["allowed"],
        true
    );
    assert_eq!(
        check(
            &w,
            json!({"user": "root", "verb": "invoke", "resource": "tool:a"})
        )
        .await
        .body["allowed"],
        false
    );
    // Validation.
    for (body, status, code, field) in [
        (
            json!({"user": "alice", "verb": "launch", "resource": "tool:a"}),
            400,
            "invalid_verb",
            "verb",
        ),
        (
            json!({"user": "alice", "verb": "invoke", "resource": "tool a"}),
            400,
            "invalid_resource",
            "resource",
        ),
        (
            json!({"user": "ghost", "verb": "invoke", "resource": "tool:a"}),
            404,
            "not_found",
            "user",
        ),
        (
            json!({"user": "alice", "verb": "invoke", "resource": "tool:a", "channel_instance": "nope"}),
            404,
            "not_found",
            "channel_instance",
        ),
        (
            json!({"user": "alice", "verb": "invoke", "resource": "tool:a", "extra": 1}),
            400,
            "unknown_field",
            "extra",
        ),
        (
            json!({"verb": "invoke", "resource": "tool:a"}),
            400,
            "missing_field",
            "user",
        ),
    ] {
        let r = check(&w, body.clone()).await;
        assert_eq!(
            (r.status, r.body["code"].as_str(), r.body["field"].as_str()),
            (status, Some(code), Some(field)),
            "{body}: {}",
            r.body
        );
    }
}

#[tokio::test]
async fn an_operator_without_the_reads_gets_403_from_the_dry_run_before_any_validation() {
    let w = world().await;
    // The grant comes before the body: an invalid body from a refused operator is a 403, as on every grant route.
    let r = send(
        &w,
        "usersonly",
        Method::POST,
        "/admin/authz/check",
        Some(json!({"bogus": true})),
    )
    .await;
    assert_eq!(r.status, 403);
}

// ------------------------------------------------------------------------------------------------ who can see a user

async fn watchers(w: &W, who: &str, user: &str, query: &str) -> Resp {
    send(
        w,
        who,
        Method::GET,
        &format!("/admin/users/{user}/watchers{query}"),
        None,
    )
    .await
}

async fn operator_user(w: &W, name: &str, status: &str) -> Uuid {
    let id = insert_user(&w.pool, name).await;
    if status != "active" {
        sqlx::query(r#"UPDATE "user" SET status = $2 WHERE id = $1"#)
            .bind(id.0)
            .bind(status)
            .execute(&w.pool)
            .await
            .unwrap();
    }
    id.0
}

async fn group(w: &W, name: &str, members: &[Uuid]) -> String {
    let id = Uuid::new_v4();
    sqlx::query(r#"INSERT INTO "group" (id, name) VALUES ($1, $2)"#)
        .bind(id)
        .bind(name)
        .execute(&w.pool)
        .await
        .unwrap();
    for m in members {
        sqlx::query("INSERT INTO group_member (group_id, user_id) VALUES ($1, $2)")
            .bind(id)
            .bind(m)
            .execute(&w.pool)
            .await
            .unwrap();
    }
    id.to_string()
}

type Via = Vec<(String, String, Option<String>)>;

fn operators_by_name(body: &Value) -> HashMap<String, (Vec<String>, Via)> {
    body["operators"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| {
            let sees = o["sees"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s.as_str().unwrap().to_string())
                .collect();
            let via = o["via"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| {
                    (
                        v["role"].as_str().unwrap().to_string(),
                        v["subject_kind"].as_str().unwrap().to_string(),
                        v["group"].as_str().map(str::to_string),
                    )
                })
                .collect();
            (
                o["user"]["username"].as_str().unwrap().to_string(),
                (sees, via),
            )
        })
        .collect()
}

#[tokio::test]
async fn watchers_lists_the_operators_who_see_every_user_by_role_and_how() {
    let w = world().await;
    // Direct binding, one resource.
    let direct = operator_user(&w, "op-direct", "active").await;
    role(
        &w.pool,
        "turns-reader",
        &[("read", "admin:turns"), ("invoke", "tool:x")],
    )
    .await;
    bind(&w.pool, "turns-reader", "user", &direct.to_string()).await;
    // Group binding; `admin` on audit counts as read.
    let viagroup = operator_user(&w, "op-group", "active").await;
    let auditors = group(&w, "auditors", &[viagroup]).await;
    role(&w.pool, "audit-admin", &[("admin", "admin:audit")]).await;
    bind(&w.pool, "audit-admin", "group", &auditors).await;
    // One role reached through two groups, and also directly.
    let multi = operator_user(&w, "op-multi", "active").await;
    let g1 = group(&w, "g-one", &[multi]).await;
    let g2 = group(&w, "g-two", &[multi]).await;
    role(
        &w.pool,
        "usage-reader",
        &[("read", "admin:usage"), ("read", "admin:tasks")],
    )
    .await;
    for (kind, subject) in [
        ("group", g2.as_str()),
        ("group", g1.as_str()),
        ("user", &multi.to_string()),
    ] {
        bind(&w.pool, "usage-reader", kind, subject).await;
    }
    // Disabled, and a role that grants none of the resources: not listed.
    let off = operator_user(&w, "op-off", "disabled").await;
    role(&w.pool, "convs", &[("read", "admin:conversations")]).await;
    bind(&w.pool, "convs", "user", &off.to_string()).await;
    let other = operator_user(&w, "not-an-operator", "active").await;
    role(
        &w.pool,
        "users-only",
        &[("read", "admin:users"), ("invoke", "tool:audit")],
    )
    .await;
    bind(&w.pool, "users-only", "user", &other.to_string()).await;

    let r = watchers(&w, "reader", "nobody", "").await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.body["user"]["username"], "nobody");
    assert_eq!(r.body["truncated"], false);
    let ops = operators_by_name(&r.body);
    let every = [
        "approvals",
        "turns",
        "agent_runs",
        "tasks",
        "usage",
        "audit",
        "conversations",
        "exports",
    ];
    // The superuser sees everything (wildcard); alice's `read admin:users` is not one of the resources.
    assert_eq!(ops["root"].0, every);
    assert_eq!(
        ops["op-direct"],
        (
            vec!["turns".to_string()],
            vec![("turns-reader".to_string(), "user".to_string(), None)]
        )
    );
    assert_eq!(
        ops["op-group"],
        (
            vec!["audit".to_string()],
            vec![(
                "audit-admin".to_string(),
                "group".to_string(),
                Some("auditors".to_string())
            )]
        )
    );
    assert_eq!(ops["op-multi"].0, ["tasks", "usage"]);
    assert_eq!(
        ops["op-multi"].1,
        [
            (
                "usage-reader".to_string(),
                "group".to_string(),
                Some("g-one".to_string())
            ),
            (
                "usage-reader".to_string(),
                "group".to_string(),
                Some("g-two".to_string())
            ),
            ("usage-reader".to_string(), "user".to_string(), None),
        ],
        "sorted, each source once"
    );
    for absent in ["op-off", "not-an-operator", "alice", "reader", "nobody"] {
        assert!(
            !ops.contains_key(absent),
            "{absent} is not an operator by role"
        );
    }
    // The user asked about is listed when they are one.
    let r = watchers(&w, "reader", "op-direct", "").await;
    assert!(operators_by_name(&r.body).contains_key("op-direct"));
    // Each operator entry has exactly these keys.
    let first = r.body["operators"][0].as_object().unwrap();
    assert_eq!(
        first.keys().cloned().collect::<BTreeSet<_>>(),
        ["sees", "user", "via"].map(String::from).into()
    );
}

#[tokio::test]
async fn watchers_shows_the_delegates_only_to_a_caller_who_may_read_access_grants() {
    let w = world().await;
    let all = [Scope::ApprovalsRead];
    let active = dh::grant(&w.pool, "carol", "alice", &all, "root").await;
    let revoked = dh::grant(&w.pool, "wild", "alice", &all, "root").await;
    dh::revoke(&w.pool, revoked, "root").await;
    // No `read admin:access_grants`: the key is present and null, the operators part is still served.
    let r = watchers(&w, "reader", "alice", "").await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.as_object().unwrap().contains_key("delegates"));
    assert_eq!(r.body["delegates"], Value::Null);
    assert!(!r.body.to_string().contains("carol"), "{}", r.body);
    assert!(!r.body["operators"].as_array().unwrap().is_empty());
    // The superuser: the grants in force, as `GET /admin/access-grants?target=` shows them; `all=true` adds the revoked one.
    let r = watchers(&w, "root", "alice", "").await.body;
    let items = r["delegates"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(
        (&items[0]["id"], &items[0]["delegate"]["username"]),
        (&json!(active), &json!("carol"))
    );
    let listed = send(
        &w,
        "root",
        Method::GET,
        "/admin/access-grants?target=alice&active=true",
        None,
    )
    .await;
    assert_eq!(
        listed.body["items"], r["delegates"],
        "the same objects as the grants route"
    );
    let r = watchers(&w, "root", "alice", "?all=true").await.body;
    assert_eq!(r["delegates"].as_array().unwrap().len(), 2);
    assert_eq!(r["truncated"], false);
    // Twin: the reader holding the grants read gets them.
    grant_role(
        &w.pool,
        "user",
        &w.ids["reader"].0.to_string(),
        "read",
        "admin:access_grants",
    )
    .await;
    let r = watchers(&w, "reader", "alice", "").await.body;
    assert_eq!(r["delegates"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn watchers_needs_the_roles_users_and_groups_reads_and_validates() {
    let w = world().await;
    for (who, missing) in [("rolesonly", "admin:users"), ("nogroups", "admin:groups")] {
        let r = watchers(&w, who, "alice", "").await;
        assert_eq!(
            (r.status, r.body["required_permission"].clone()),
            (403, json!(missing)),
            "{who}"
        );
    }
    let r = watchers(&w, "usersonly", "alice", "").await;
    assert_eq!(
        (r.status, r.body["required_permission"].clone()),
        (403, json!("admin:roles"))
    );
    let r = watchers(&w, "reader", "no-such-user", "").await;
    assert_eq!(
        (r.status, r.body["field"].clone()),
        (404, json!("username"))
    );
    let r = watchers(&w, "reader", "alice", "?bogus=1").await;
    assert_eq!(
        (r.status, r.body["code"].clone()),
        (400, json!("unknown_parameter"))
    );
}

/// An engine that decides and audits like the real one but has no dry run (the trait defaults).
struct NoDryRun(SqlPolicyEngine);

#[async_trait::async_trait]
impl PolicyEngine for NoDryRun {
    async fn authorize(&self, req: &AuthzRequest) -> anyhow::Result<Decision> {
        self.0.authorize(req).await
    }
    async fn effective_grants(
        &self,
        principal: PrincipalId,
    ) -> anyhow::Result<kubeclaw_policy::PermissionSet> {
        self.0.effective_grants(principal).await
    }
}

#[tokio::test]
async fn an_engine_without_a_dry_run_answers_501_not_supported() {
    let w = world_tuned(|mut s| {
        let pool = s.pool.clone();
        s.policy = std::sync::Arc::new(NoDryRun(SqlPolicyEngine::new(pool)));
        s
    })
    .await;
    let r = send(
        &w,
        "root",
        Method::POST,
        "/admin/authz/check",
        Some(json!({"user": "alice", "verb": "invoke", "resource": "tool:a"})),
    )
    .await;
    assert_eq!(
        (r.status, r.body["code"].clone()),
        (501, json!("not_supported")),
        "{}",
        r.body
    );
    // The report without a channel does not need a dry run; with one it does.
    assert_eq!(report(&w, "root", "alice", "").await.status, 200);
    let r = report(&w, "root", "alice", "?channel_instance=chan-ok").await;
    assert_eq!(
        (r.status, r.body["code"].clone()),
        (501, json!("not_supported")),
        "{}",
        r.body
    );
}

#[tokio::test]
async fn a_role_reached_through_two_groups_names_each_group_once_in_order() {
    let w = world().await;
    let u = operator_user(&w, "twice", "active").await;
    let g2 = group(&w, "zz-group", &[u]).await;
    let g1 = group(&w, "aa-group", &[u]).await;
    role(&w.pool, "shared", &[("invoke", "tool:shared")]).await;
    bind(&w.pool, "shared", "group", &g2).await;
    bind(&w.pool, "shared", "group", &g1).await;
    let r = report(&w, "reader", "twice", "").await.body;
    assert_eq!(
        via_of(&r, "invoke", "tool:shared"),
        [
            ("shared", "group", Some("aa-group")),
            ("shared", "group", Some("zz-group"))
        ]
    );
}

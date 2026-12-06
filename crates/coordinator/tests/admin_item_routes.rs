//! Item URLs with GET for every admin resource, body-less DELETE for bindings / identities / quota, the one `user` vocabulary
//! (`user=<username>` filters; rows carry `user_id` + `username`), and mutations that return the stored resource (forgejo #26,
//! #31, #32).
mod common;

use std::sync::Arc;

use common::{
    http_login, spawn_admin_server, spawn_admin_server_full, spawn_admin_server_with_turns,
};
use kubeclaw_broker::Catalog;
use kubeclaw_coordinator::secrets::writer::{FakeSecretWriter, SecretWriteError};
use kubeclaw_coordinator::secrets::{BackendKind, SecretsConfig};
use kubeclaw_coordinator::turn::control::{Admission, Entered, Owner, SlotKey, TurnControl};
use kubeclaw_store::schedule::Trigger;
use kubeclaw_store::seed_admin;
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{
    grant_role_verb, insert_local_user, insert_schedule, insert_user,
};
use serde_json::{json, Value};

const ROOT_PW: &str = "pw-root-admin-1";

/// `http://addr/admin/<segments...>`, each segment one percent-encoded path segment.
fn item_url(addr: std::net::SocketAddr, segments: &[&str]) -> String {
    let mut u = reqwest::Url::parse(&format!("http://{addr}/admin")).unwrap();
    u.path_segments_mut().unwrap().extend(segments);
    u.to_string()
}

struct Admin {
    addr: std::net::SocketAddr,
    token: String,
    http: reqwest::Client,
}

impl Admin {
    async fn new(addr: std::net::SocketAddr) -> Admin {
        let token = http_login(addr, "root", ROOT_PW).await;
        Admin {
            addr,
            token,
            http: reqwest::Client::new(),
        }
    }
    async fn get(&self, segments: &[&str]) -> reqwest::Response {
        self.http
            .get(item_url(self.addr, segments))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap()
    }
    async fn delete(&self, segments: &[&str]) -> reqwest::Response {
        self.http
            .delete(item_url(self.addr, segments))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap()
    }
    /// `Value::Null` sends no body (the routes that take none refuse one).
    async fn post(&self, segments: &[&str], body: Value) -> reqwest::Response {
        let req = self
            .http
            .post(item_url(self.addr, segments))
            .bearer_auth(&self.token);
        let req = if body.is_null() { req } else { req.json(&body) };
        req.send().await.unwrap()
    }
    /// `Value::Null` sends no body (the routes that take none refuse one).
    async fn put(&self, segments: &[&str], body: Value) -> reqwest::Response {
        let req = self
            .http
            .put(item_url(self.addr, segments))
            .bearer_auth(&self.token);
        let req = if body.is_null() { req } else { req.json(&body) };
        req.send().await.unwrap()
    }
}

async fn json_of(r: reqwest::Response) -> Value {
    r.json().await.unwrap()
}

#[tokio::test]
async fn users_and_groups_have_item_urls_and_mutations_return_the_resource() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed_admin(&pool, "root", ROOT_PW).await.unwrap();
    let a = Admin::new(spawn_admin_server(pool.clone()).await).await;

    // POST returns the created user; GET returns the same resource.
    let created = a
        .post(
            &["users"],
            json!({"username": "carol", "password": "a long enough password"}),
        )
        .await;
    assert_eq!(created.status(), 201);
    let created = json_of(created).await;
    assert_eq!(created["username"], "carol");
    assert_eq!(created["status"], "active");
    let user_id = created["id"].as_str().unwrap();
    assert!(uuid::Uuid::parse_str(user_id).is_ok(), "id is a UUID");
    assert!(
        created.get("user_id").is_none(),
        "one vocabulary: the resource's own id is `id`"
    );
    assert!(!created.to_string().contains("a long enough password"));
    assert_eq!(json_of(a.get(&["users", "carol"]).await).await, created);

    // The list rows are the same resource, so a row's `username` feeds the item URL back.
    let list = json_of(a.get(&["users"]).await).await;
    assert!(list["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|u| u["id"] == user_id && u["username"] == "carol"));

    // Unknown user: the JSON 404.
    let missing = a.get(&["users", "ghost"]).await;
    assert_eq!(missing.status(), 404);
    assert_eq!(json_of(missing).await["code"], "not_found");

    // set-password / disable / enable answer with the user resource, never the password.
    let pw = a
        .post(
            &["users", "carol", "password"],
            json!({"password": "another long password"}),
        )
        .await;
    assert_eq!(pw.status(), 200);
    let pw = json_of(pw).await;
    assert_eq!(pw["username"], "carol");
    assert!(!pw.to_string().contains("another long password"));
    let off = json_of(a.post(&["users", "carol", "disable"], Value::Null).await).await;
    assert_eq!(off["status"], "disabled");
    let on = json_of(a.post(&["users", "carol", "enable"], Value::Null).await).await;
    assert_eq!(on["status"], "active");

    // Groups: POST returns the group, GET :name returns it, a member PUT returns the member.
    let g = a.post(&["groups"], json!({"name": "ops"})).await;
    assert_eq!(g.status(), 201);
    assert_eq!(
        json_of(g).await,
        json!({"name": "ops", "local_members": 0, "idp_members": 0})
    );
    let member = a
        .put(&["groups", "ops", "members", "carol"], Value::Null)
        .await;
    assert_eq!(member.status(), 201);
    assert_eq!(
        json_of(member).await,
        json!({"user": {"id": user_id, "username": "carol", "integration": false}, "source": "local"})
    );
    assert_eq!(
        json_of(a.get(&["groups", "ops"]).await).await,
        json!({"name": "ops", "local_members": 1, "idp_members": 0})
    );
    assert_eq!(a.get(&["groups", "nope"]).await.status(), 404);
}

#[tokio::test]
async fn the_read_verb_is_enough_for_the_new_item_gets_but_not_for_mutations() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed_admin(&pool, "root", ROOT_PW).await.unwrap();
    let reader = insert_local_user(&pool, "reader", "pw-reader-xxxx").await;
    for resource in ["admin:users", "admin:groups"] {
        grant_role_verb(&pool, "user", &reader.to_string(), "read", resource).await;
    }
    let addr = spawn_admin_server(pool.clone()).await;
    let root = Admin::new(addr).await;
    assert_eq!(
        root.post(&["groups"], json!({"name": "g1"})).await.status(),
        201
    );
    let c = reqwest::Client::new();
    let t = http_login(addr, "reader", "pw-reader-xxxx").await;
    for segs in [&["users", "reader"][..], &["groups", "g1"][..]] {
        let r = c
            .get(item_url(addr, segs))
            .bearer_auth(&t)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{segs:?}");
    }
    // Positive control for the refusal: the same user cannot mutate, and the error names the verb.
    let r = c
        .post(item_url(addr, &["groups"]))
        .bearer_auth(&t)
        .json(&json!({"name": "g2"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    assert_eq!(json_of(r).await["required_permission"], "admin:groups");
    // A user holding no grant at all on the resource cannot read it.
    let other = insert_local_user(&pool, "other", "pw-other-xxxx").await;
    grant_role_verb(&pool, "user", &other.to_string(), "read", "admin:quota").await;
    let t2 = http_login(addr, "other", "pw-other-xxxx").await;
    let r = c
        .get(item_url(addr, &["users", "reader"]))
        .bearer_auth(&t2)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
}

#[tokio::test]
async fn bindings_have_a_body_less_item_path_and_the_old_body_delete_is_gone() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed_admin(&pool, "root", ROOT_PW).await.unwrap();
    insert_user(&pool, "dave", None, "active").await;
    let a = Admin::new(spawn_admin_server(pool.clone()).await).await;

    // PUT /admin/roles/:name answers with the stored role.
    let role = a
        .put(
            &["roles", "viewer"],
            json!({"permissions": [{"verb": "invoke", "resource": "tool:x"}]}),
        )
        .await;
    assert_eq!(role.status(), 201);
    assert_eq!(
        json_of(role).await,
        json!({"name": "viewer", "permissions": [{"verb": "invoke", "resource": "tool:x"}]})
    );

    // POST returns the binding (a user binding names the username and carries user_id).
    let b = a
        .post(
            &["bindings"],
            json!({"role": "viewer", "subject_kind": "user", "subject": "dave"}),
        )
        .await;
    assert_eq!(b.status(), 201);
    let b = json_of(b).await;
    assert_eq!(b["role"], "viewer");
    assert_eq!(b["subject_kind"], "user");
    assert_eq!(b["subject"], "dave");
    assert!(uuid::Uuid::parse_str(b["user"]["id"].as_str().unwrap()).is_ok());
    assert_eq!(b["user"]["username"], "dave");

    // GET on the item path returns the same row, and the list's `subject` feeds straight back into it.
    let got = a.get(&["bindings", "viewer", "user", "dave"]).await;
    assert_eq!(got.status(), 200);
    let got = json_of(got).await;
    assert_eq!(got["subject"], "dave");
    let listed = json_of(a.get(&["bindings"]).await).await;
    let row = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"] == "viewer")
        .unwrap();
    assert_eq!(
        row["subject"], "dave",
        "a list row's subject is the username, not the UUID"
    );
    // The subject filter speaks the same vocabulary.
    let filtered = json_of(
        a.http
            .get(format!("http://{}/admin/bindings?subject=dave", a.addr))
            .bearer_auth(&a.token)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(filtered["items"].as_array().unwrap().len(), 1);

    // The old body DELETE on the collection no longer exists.
    let old = a
        .http
        .delete(format!("http://{}/admin/bindings", a.addr))
        .bearer_auth(&a.token)
        .json(&json!({"role": "viewer", "subject_kind": "user", "subject": "dave"}))
        .send()
        .await
        .unwrap();
    assert_eq!(old.status(), 405);
    assert_eq!(
        a.get(&["bindings", "viewer", "user", "dave"])
            .await
            .status(),
        200
    );

    // DELETE on the item path, no body: 204, then 404.
    assert_eq!(
        a.delete(&["bindings", "viewer", "user", "dave"])
            .await
            .status(),
        204
    );
    assert_eq!(
        a.get(&["bindings", "viewer", "user", "dave"])
            .await
            .status(),
        404
    );
    assert_eq!(
        a.delete(&["bindings", "viewer", "user", "dave"])
            .await
            .status(),
        204
    );
}

#[tokio::test]
async fn identities_have_a_body_less_item_path_with_encoded_subjects() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed_admin(&pool, "root", ROOT_PW).await.unwrap();
    insert_user(&pool, "erin", None, "active").await;
    let a = Admin::new(spawn_admin_server(pool.clone()).await).await;

    // A Matrix id has `@` and `:`; the second subject has a `/`, which must stay inside its segment.
    for subject in ["@erin:example.org", "weird/subject?x=1#y"] {
        let linked = a
            .post(
                &["identities"],
                json!({"provider": "channel:matrix", "subject": subject, "username": "erin"}),
            )
            .await;
        assert_eq!(linked.status(), 201, "{subject}");
        let linked = json_of(linked).await;
        assert_eq!(linked["subject"], subject);
        assert_eq!(linked["user"]["username"], "erin");
        assert!(uuid::Uuid::parse_str(linked["user"]["id"].as_str().unwrap()).is_ok());

        let got = a.get(&["identities", "channel:matrix", subject]).await;
        assert_eq!(got.status(), 200, "{subject}");
        assert_eq!(json_of(got).await, linked);
    }
    assert_eq!(
        a.get(&["identities", "channel:matrix", "nobody"])
            .await
            .status(),
        404
    );

    // The old body DELETE on the collection is gone.
    let old = a
        .http
        .delete(format!("http://{}/admin/identities", a.addr))
        .bearer_auth(&a.token)
        .json(&json!({"provider": "channel:matrix", "subject": "@erin:example.org"}))
        .send()
        .await
        .unwrap();
    assert_eq!(old.status(), 405);

    for subject in ["@erin:example.org", "weird/subject?x=1#y"] {
        assert_eq!(
            a.delete(&["identities", "channel:matrix", subject])
                .await
                .status(),
            204,
            "{subject}"
        );
        assert_eq!(
            a.get(&["identities", "channel:matrix", subject])
                .await
                .status(),
            404,
            "{subject}"
        );
        assert_eq!(
            a.delete(&["identities", "channel:matrix", subject])
                .await
                .status(),
            204
        );
    }
}

#[tokio::test]
async fn quota_buckets_have_an_item_path_and_put_returns_the_bucket() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed_admin(&pool, "root", ROOT_PW).await.unwrap();
    insert_user(&pool, "frank", None, "active").await;
    let a = Admin::new(spawn_admin_server(pool.clone()).await).await;
    let body = json!({"subject": {"user": "frank"}, "kind": "llm_turn", "capacity": 5.0, "refill_per_second": 1.0});

    let put = a.put(&["quota"], body.clone()).await;
    assert_eq!(put.status(), 201);
    let put = json_of(put).await;
    assert_eq!(put["subject"], json!({"user": "frank"}));
    assert_eq!(put["kind"], "llm_turn");
    assert_eq!(put["capacity"], 5.0);
    let again = a.put(&["quota"], body).await;
    assert_eq!(again.status(), 200, "an update is a 200 with the bucket");
    assert_eq!(json_of(again).await["kind"], "llm_turn");

    assert_eq!(
        json_of(a.get(&["quota", "user", "frank", "llm_turn"]).await).await["capacity"],
        5.0
    );
    assert_eq!(
        a.get(&["quota", "user", "frank", "tool_invocation"])
            .await
            .status(),
        404
    );
    assert_eq!(
        a.get(&["quota", "robot", "frank", "llm_turn"])
            .await
            .status(),
        400
    );
    assert_eq!(
        a.get(&["quota", "user", "frank", "bogus"]).await.status(),
        400
    );

    // The old body DELETE on the collection is gone; the item path deletes without a body.
    let old = a
        .http
        .delete(format!("http://{}/admin/quota", a.addr))
        .bearer_auth(&a.token)
        .json(&json!({"subject": {"user": "frank"}, "kind": "llm_turn"}))
        .send()
        .await
        .unwrap();
    assert_eq!(old.status(), 405);
    assert_eq!(
        a.delete(&["quota", "user", "frank", "llm_turn"])
            .await
            .status(),
        204
    );
    assert_eq!(
        a.get(&["quota", "user", "frank", "llm_turn"])
            .await
            .status(),
        404
    );
    // The repeat of a delete is 204.
    assert_eq!(
        a.delete(&["quota", "user", "frank", "llm_turn"])
            .await
            .status(),
        204
    );
}

#[tokio::test]
async fn schedules_and_turns_have_item_gets_and_a_user_filter() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed_admin(&pool, "root", ROOT_PW).await.unwrap();
    let alice = insert_user(&pool, "alice", None, "active").await;
    let bob = insert_user(&pool, "bob", None, "active").await;
    let sa = insert_schedule(
        &pool,
        alice,
        "chan-a",
        "c1",
        "p",
        Trigger::Cron("0 0 * * * *".into()),
    )
    .await;
    insert_schedule(
        &pool,
        bob,
        "chan-a",
        "c2",
        "p",
        Trigger::Cron("0 0 * * * *".into()),
    )
    .await;
    let turns = Arc::new(TurnControl::default());
    let a = Admin::new(spawn_admin_server_with_turns(pool.clone(), turns.clone()).await).await;

    // Schedules: GET :id, rows carry user_id + username, the `user` filter, no `principal`.
    let one = a.get(&["schedules", &sa.0.to_string()]).await;
    assert_eq!(one.status(), 200);
    let one = json_of(one).await;
    assert_eq!(one["id"], sa.0.to_string());
    assert_eq!(one["user"]["username"], "alice");
    assert_eq!(one["user"]["id"], alice.to_string());
    assert!(one.get("principal").is_none());
    assert_eq!(
        a.get(&["schedules", &uuid::Uuid::new_v4().to_string()])
            .await
            .status(),
        404
    );
    assert_eq!(a.get(&["schedules", "not-a-uuid"]).await.status(), 400);
    let by_user = json_of(
        a.http
            .get(format!("http://{}/admin/schedules?user=bob", a.addr))
            .bearer_auth(&a.token)
            .send()
            .await
            .unwrap(),
    )
    .await;
    let items = by_user["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["user"]["username"], "bob");

    // Turns: GET :turn_id, the `user` filter, user_id + username on rows.
    let (t_a, t_b) = (
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
    );
    let adm = |id: &str, who: uuid::Uuid| Admission {
        turn_id: id.to_string(),
        owner: Owner::new(PrincipalId(who), ""),
        idempotency_key: None,
    };
    let Entered::Running(_g1) = turns.enter(SlotKey::new("chan-a", "c1"), adm(&t_a, alice)) else {
        panic!("idle key")
    };
    let Entered::Running(_g2) = turns.enter(SlotKey::new("chan-a", "c2"), adm(&t_b, bob)) else {
        panic!("idle key")
    };
    let turn = a.get(&["turns", &t_a]).await;
    assert_eq!(turn.status(), 200);
    let turn = json_of(turn).await;
    assert_eq!(turn["id"], t_a);
    assert_eq!(turn["user"]["username"], "alice");
    assert_eq!(turn["user"]["id"], alice.to_string());
    assert!(turn.get("principal").is_none());
    assert_eq!(
        a.get(&["turns", &uuid::Uuid::new_v4().to_string()])
            .await
            .status(),
        404
    );
    assert_eq!(a.get(&["turns", "t-run"]).await.status(), 400);
    let filtered = json_of(
        a.http
            .get(format!("http://{}/admin/turns?user=bob", a.addr))
            .bearer_auth(&a.token)
            .send()
            .await
            .unwrap(),
    )
    .await;
    let items = filtered["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], t_b);
    let ghost = a
        .http
        .get(format!("http://{}/admin/turns?user=ghost", a.addr))
        .bearer_auth(&a.token)
        .send()
        .await
        .unwrap();
    assert_eq!(ghost.status(), 404);
    assert_eq!(json_of(ghost).await["field"], "user");
}

#[tokio::test]
async fn audit_rows_carry_user_id_and_username_and_filter_on_user() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed_admin(&pool, "root", ROOT_PW).await.unwrap();
    let a = Admin::new(spawn_admin_server(pool.clone()).await).await;
    let root_id: uuid::Uuid =
        sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'root'"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    // The login and the first admin call each wrote authorization audit rows for root.
    assert_eq!(a.get(&["users"]).await.status(), 200);
    let rows = json_of(
        a.http
            .get(format!("http://{}/admin/audit/authz?user=root", a.addr))
            .bearer_auth(&a.token)
            .send()
            .await
            .unwrap(),
    )
    .await;
    let items = rows["items"].as_array().unwrap();
    assert!(!items.is_empty());
    for row in items {
        assert_eq!(row["user"]["username"], "root");
        assert_eq!(row["user"]["id"], root_id.to_string());
    }
}

#[tokio::test]
async fn services_and_secrets_have_item_gets_and_one_vocabulary() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed_admin(&pool, "root", ROOT_PW).await.unwrap();
    let alice = insert_user(&pool, "alice", None, "active").await;
    let writer = Arc::new(FakeSecretWriter::new());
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
    let a = Admin::new(addr).await;

    // Secrets: PUT returns the metadata, GET :name returns it, neither carries the value.
    const VALUE: &str = "sk-very-secret-value";
    let put = a.put(&["secrets", "acme"], json!({"value": VALUE})).await;
    assert_eq!(put.status(), 201);
    let put = json_of(put).await;
    assert_eq!(put["name"], "acme");
    assert_eq!(put["mode"], "managed");
    assert_eq!(put["version"], 1);
    assert!(!put.to_string().contains(VALUE));
    let got = a.get(&["secrets", "acme"]).await;
    assert_eq!(got.status(), 200);
    let got = json_of(got).await;
    assert_eq!(got["name"], "acme");
    assert_eq!(got["kind"], "shared");
    assert!(
        !got.to_string().contains(VALUE),
        "GET returns metadata, never the value"
    );
    assert_eq!(a.get(&["secrets", "missing"]).await.status(), 404);
    let reg = a
        .post(
            &["secrets"],
            json!({"name": "ext", "external_ref": "k8s:s#k"}),
        )
        .await;
    assert_eq!(reg.status(), 201);
    let reg = json_of(reg).await;
    assert_eq!(
        (
            reg["name"].as_str(),
            reg["mode"].as_str(),
            reg["external_ref"].as_str()
        ),
        (Some("ext"), Some("external"), Some("k8s:s#k"))
    );

    // Services: operator POST + a user-owned row; both views speak user_id/username.
    let created = a
        .post(
            &["services"],
            json!({"name": "crm", "url": "https://crm.acme.test", "auth": "bearer", "per_user": true}),
        )
        .await;
    assert_eq!(created.status(), 201);
    let created = json_of(created).await;
    let id = created["id"].as_str().unwrap().to_string();
    assert!(created["user"].is_null());
    assert!(
        created.get("owner").is_none()
            && created.get("owner_id").is_none()
            && created.get("user_id").is_none()
    );
    let owned = uuid::Uuid::new_v4();
    common::seed_service(
        &pool,
        &common::SeedService {
            id: owned,
            name: "mine",
            owner: Some(alice),
            scope: "per_user",
            status: "active",
            shared_secret: None,
        },
    )
    .await;
    let one = json_of(a.get(&["services", &owned.to_string()]).await).await;
    assert_eq!(one["user"]["username"], "alice");
    assert_eq!(one["user"]["id"], alice.to_string());
    assert_eq!(json_of(a.get(&["services", &id]).await).await, created);
    assert_eq!(
        a.get(&["services", &uuid::Uuid::new_v4().to_string()])
            .await
            .status(),
        404
    );
    let by_user = json_of(
        a.http
            .get(format!("http://{addr}/admin/services?user=alice"))
            .bearer_auth(&a.token)
            .send()
            .await
            .unwrap(),
    )
    .await;
    let names: Vec<&str> = by_user["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["mine"]);

    // DELETE: pending (backend down) is a 202 with a JSON body; done is a 204 with none.
    common::seed_user_secret(&pool, alice, &id).await;
    writer.seed(Some(alice), &id, "k", None);
    writer.set_failure(Some(SecretWriteError::Unavailable("down".into())));
    let pending = a.delete(&["services", &id]).await;
    assert_eq!(pending.status(), 202);
    assert_eq!(json_of(pending).await, json!({"status": "deleting"}));
    writer.set_failure(None);
    let done = a.delete(&["services", &id]).await;
    assert_eq!(done.status(), 204);
    assert!(done.text().await.unwrap().is_empty());
}

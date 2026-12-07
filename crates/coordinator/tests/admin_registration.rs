mod common;
use kubeclaw_test_support::fixtures::{grant_role_verb, insert_local_user};
use serde_json::{json, Value};

async fn setup(grant_verb: Option<(&str, &str)>) -> (sqlx::PgPool, kubeclaw_test_support::Guard, std::net::SocketAddr, reqwest::Client, String) {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let u = insert_local_user(&pool, "ops", "correct horse battery").await;
    let (verb, res) = grant_verb.unwrap_or(("admin", "admin:*"));
    grant_role_verb(&pool, "user", &u.to_string(), verb, res).await;
    let addr = common::spawn_admin_server(pool.clone()).await;
    let c = reqwest::Client::new();
    let t = c.post(format!("http://{addr}/v1/session")).json(&json!({"type":"local","username":"ops","password":"correct horse battery"}))
        .send().await.unwrap().json::<Value>().await.unwrap()["token"].as_str().unwrap().to_string();
    (pool, g, addr, c, t)
}
async fn put(c: &reqwest::Client, addr: std::net::SocketAddr, t: &str, body: Value) -> (u16, Value) {
    let r = c.put(format!("http://{addr}/admin/registration")).bearer_auth(t).json(&body).send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}
async fn get(c: &reqwest::Client, addr: std::net::SocketAddr, t: &str) -> (u16, Value) {
    let r = c.get(format!("http://{addr}/admin/registration")).bearer_auth(t).send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn get_returns_the_seeded_open_policy_and_put_replaces_it_audited() {
    let (pool, _g, addr, c, t) = setup(None).await;
    let (s, v) = get(&c, addr, &t).await;
    assert_eq!(s, 200);
    assert_eq!((v["mode"].as_str(), v["pending_max"].as_i64()), (Some("open"), Some(1000)));
    assert_eq!(v["allowed_groups"], json!([]));
    assert!(v["updated_by"].is_null(), "the seeded default has no author: {v}");
    let (s, v) = put(&c, addr, &t, json!({"mode":"approval","allowed_groups":[" staff ","staff"],"allowed_email_domains":["Corp.COM"],"pending_max":25})).await;
    assert_eq!(s, 200);
    assert_eq!(v["allowed_groups"], json!(["staff"]));
    assert_eq!(v["allowed_email_domains"], json!(["corp.com"]));
    assert!(v["updated_by"]["id"].is_string() && v["updated_by"]["username"].is_string(), "{v}");
    assert!(v["updated_by"]["integration"].is_boolean());
    let (_, g) = get(&c, addr, &t).await;
    assert_eq!(g["mode"], "approval");
    assert_eq!(g["allowed_email_domains"], json!(["corp.com"]), "GET returns the domain lowercased");
    let reason: String = sqlx::query_scalar("SELECT reason FROM authz_audit WHERE resource = 'admin:registration' AND verb = 'admin' AND reason LIKE 'mode=%'").fetch_one(&pool).await.unwrap();
    assert_eq!(reason, "mode=approval;groups=staff;domains=corp.com;pending_max=25");
}

/// An uppercase domain is stored lowercased: `evaluate_registration` compares entries exactly as stored.
#[tokio::test]
async fn an_uppercase_domain_is_stored_lowercased_in_the_database() {
    let (pool, _g, addr, c, t) = setup(None).await;
    assert_eq!(put(&c, addr, &t, json!({"mode":"open","allowed_email_domains":["Example.COM"],"pending_max":10})).await.0, 200);
    let stored: Vec<String> = sqlx::query_scalar("SELECT allowed_email_domains FROM registration_policy WHERE id = 1").fetch_one(&pool).await.unwrap();
    assert_eq!(stored, ["example.com"]);
    assert_eq!(get(&c, addr, &t).await.1["allowed_email_domains"], json!(["example.com"]));
}

#[tokio::test]
async fn put_is_a_full_document_replace_so_omitted_lists_clear_the_gate() {
    let (_pool, _g, addr, c, t) = setup(None).await;
    put(&c, addr, &t, json!({"mode":"open","allowed_groups":["staff"],"allowed_email_domains":["corp.com"],"pending_max":10})).await;
    let (s, v) = put(&c, addr, &t, json!({"mode":"closed","pending_max":10})).await;
    assert_eq!(s, 200);
    assert_eq!((v["allowed_groups"].clone(), v["allowed_email_domains"].clone()), (json!([]), json!([])));
}

#[tokio::test]
async fn invalid_documents_are_422_with_the_field_and_change_nothing() {
    let (_pool, _g, addr, c, t) = setup(None).await;
    assert_eq!(put(&c, addr, &t, json!({"mode":"approval","allowed_groups":["x"],"allowed_email_domains":["a.com"],"pending_max":7})).await.0, 200);
    let before = get(&c, addr, &t).await.1;
    assert_eq!(before["mode"], "approval", "positive control: the baseline is not the seeded default");
    for (body, field) in [
        (json!({"mode":"Closed","pending_max":10}), "mode"),
        (json!({"mode":"open","allowed_email_domains":["a@b.com"],"pending_max":10}), "allowed_email_domains"),
        (json!({"mode":"open","allowed_groups":[""],"pending_max":10}), "allowed_groups"),
        (json!({"mode":"open","pending_max":0}), "pending_max"),
        (json!({"mode":"open","pending_max":100001}), "pending_max"),
        (json!({"mode":"open","pending_max":18446744073709551615u64}), "pending_max"),
        (json!({"mode":"open","allowed_email_domains":["*.corp.com"],"pending_max":10}), "allowed_email_domains"),
    ] {
        let (s, v) = put(&c, addr, &t, body.clone()).await;
        assert_eq!((s, v["field"].as_str()), (422, Some(field)), "{body}");
        assert_eq!(v["code"], "invalid_registration_policy");
    }
    // structurally wrong documents are 4xx (never applied): a missing mode, an unknown field, a non-integer pending_max
    for body in [json!({"pending_max":10}), json!({"mode":"open","pending_max":10,"surprise":1}), json!({"mode":"open","pending_max":"ten"})] {
        let (s, _) = put(&c, addr, &t, body.clone()).await;
        assert!((400..500).contains(&s), "{body}: {s}");
    }
    assert_eq!(get(&c, addr, &t).await.1, before, "no invalid document was applied (incl. updated_at/updated_by)");
}

#[tokio::test]
async fn the_read_grant_reads_but_cannot_write_and_an_unrelated_grant_cannot_read() {
    let (_pool, _g, addr, c, t) = setup(Some(("read", "admin:registration"))).await;
    assert_eq!(get(&c, addr, &t).await.0, 200);
    let before = get(&c, addr, &t).await.1;
    assert_eq!(put(&c, addr, &t, json!({"mode":"closed","pending_max":10})).await.0, 403);
    assert_eq!(get(&c, addr, &t).await.1, before, "the refused PUT changed nothing");
    let (_pool2, _g2, addr2, c2, t2) = setup(Some(("admin", "admin:users"))).await;
    assert_eq!(get(&c2, addr2, &t2).await.0, 403);
}

/// Lowering pending_max below the number of pending rows leaves them alone; it only affects new arrivals.
#[tokio::test]
async fn lowering_pending_max_below_the_current_pending_count_leaves_existing_rows() {
    let (pool, _g, addr, c, t) = setup(None).await;
    for i in 0..3 { kubeclaw_test_support::fixtures::insert_user(&pool, &format!("pend{i}"), None, "pending").await; }
    let (s, _) = put(&c, addr, &t, json!({"mode":"approval","pending_max":1})).await;
    assert_eq!(s, 200);
    let n: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "user" WHERE status = 'pending'"#).fetch_one(&pool).await.unwrap();
    assert_eq!(n, 3);
}

/// The policy takes effect on the very next never-seen sign-in with no restart (R18), end to end through the choke point.
#[tokio::test]
async fn a_put_changes_the_next_admission_without_a_restart() {
    use kubeclaw_coordinator::registration::{admit_with, Admission, Limiter};
    let (pool, _g, addr, c, t) = setup(None).await;
    let claims = |sub: &str| kubeclaw_coordinator::OidcClaims { issuer: "https://idp".into(), subject: sub.into(), email: None, groups: vec![], email_verified: false };
    let l = Limiter::new(std::time::Duration::from_secs(60), 100);
    assert!(matches!(admit_with(&pool, &claims("e1"), "channel:web", &l).await.unwrap(), Admission::Admitted(_)));
    put(&c, addr, &t, json!({"mode":"closed","pending_max":10})).await;
    assert!(matches!(admit_with(&pool, &claims("e2"), "channel:web", &l).await.unwrap(), Admission::Refused));
    put(&c, addr, &t, json!({"mode":"open","pending_max":10})).await;
    assert!(matches!(admit_with(&pool, &claims("e2"), "channel:web", &l).await.unwrap(), Admission::Admitted(_)));
}

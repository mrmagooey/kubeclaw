mod common;
use kubeclaw_test_support::fixtures::{grant_role_verb, insert_local_user, insert_user};
use serde_json::Value;

async fn setup() -> (
    sqlx::PgPool,
    kubeclaw_test_support::Guard,
    std::net::SocketAddr,
    reqwest::Client,
    String,
) {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let admin = insert_local_user(&pool, "root", "correct horse battery").await;
    grant_role_verb(&pool, "user", &admin.to_string(), "admin", "admin:*").await;
    let addr = common::spawn_admin_server(pool.clone()).await;
    let c = reqwest::Client::new();
    let t = c.post(format!("http://{addr}/v1/session")).json(&serde_json::json!({"type":"local","username":"root","password":"correct horse battery"}))
        .send().await.unwrap().json::<Value>().await.unwrap()["token"].as_str().unwrap().to_string();
    (pool, g, addr, c, t)
}
async fn list(
    c: &reqwest::Client,
    addr: std::net::SocketAddr,
    t: &str,
    q: &[(&str, &str)],
) -> (u16, Value) {
    let r = c
        .get(format!("http://{addr}/admin/users"))
        .query(q)
        .bearer_auth(t)
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.json().await.unwrap())
}
fn names(v: &Value) -> Vec<String> {
    v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["username"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn the_list_carries_created_at_and_status_changed_at_with_null_for_pre_upgrade_rows() {
    let (pool, _g, addr, c, t) = setup().await;
    let (s, v) = list(&c, addr, &t, &[]).await;
    assert_eq!(s, 200);
    let anon = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["username"] == "anonymous")
        .expect("the seeded anonymous principal");
    assert!(
        anon["created_at"].is_null(),
        "pre-upgrade rows have an unknown creation time"
    );
    let root = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["username"] == "root")
        .unwrap();
    assert!(root["created_at"].is_string() && root["status_changed_at"].is_string());
    let _ = pool;
}

#[tokio::test]
async fn status_and_since_until_filter_and_compose_with_pagination() {
    let (pool, _g, addr, c, t) = setup().await;
    insert_user(&pool, "u-pending-1", None, "pending").await;
    insert_user(&pool, "u-pending-2", None, "pending").await;
    insert_user(&pool, "u-disabled", None, "disabled").await;
    let (_, v) = list(&c, addr, &t, &[("status", "pending")]).await;
    assert_eq!(names(&v), ["u-pending-1", "u-pending-2"]);
    let (_, v) = list(&c, addr, &t, &[("status", "disabled")]).await;
    assert_eq!(names(&v), ["u-disabled"]);
    // pagination with a filter: limit 1 then follow the cursor
    let (_, p1) = list(&c, addr, &t, &[("status", "pending"), ("limit", "1")]).await;
    assert_eq!(names(&p1), ["u-pending-1"]);
    let cursor = p1["next_cursor"]
        .as_str()
        .expect("a second page exists")
        .to_string();
    let (_, p2) = list(
        &c,
        addr,
        &t,
        &[("status", "pending"), ("limit", "1"), ("cursor", &cursor)],
    )
    .await;
    assert_eq!(names(&p2), ["u-pending-2"]);
    assert!(p2["next_cursor"].is_null(), "the last filtered page has no next cursor");
    // created_after: a past instant keeps rows with a creation time and EXCLUDES the NULL ones (anonymous)
    let (_, v) = list(&c, addr, &t, &[("since", "2000-01-01T00:00:00Z")]).await;
    assert!(names(&v).contains(&"u-pending-1".to_string()));
    assert!(
        !names(&v).contains(&"anonymous".to_string()),
        "NULL created_at never matches a since/until window"
    );
    let (_, v) = list(&c, addr, &t, &[("since", "2999-01-01T00:00:00Z")]).await;
    assert!(names(&v).is_empty());
    // An offset written with '+' (reqwest percent-encodes it) is honoured and the window is half-open, `since` inclusive:
    // an instant just after a known user's created_at, written at +02:00, excludes that user; just before includes it.
    let (_, all) = list(&c, addr, &t, &[("status", "disabled")]).await;
    let created = chrono::DateTime::parse_from_rfc3339(all["items"][0]["created_at"].as_str().unwrap()).unwrap();
    let plus2 = chrono::FixedOffset::east_opt(2 * 3600).unwrap();
    let fmt = |d: chrono::DateTime<chrono::Utc>| d.with_timezone(&plus2).to_rfc3339();
    let after = fmt(created.with_timezone(&chrono::Utc) + chrono::Duration::milliseconds(1));
    let before = fmt(created.with_timezone(&chrono::Utc) - chrono::Duration::milliseconds(1));
    assert!(after.ends_with("+02:00"));
    let (s, v) = list(&c, addr, &t, &[("status", "disabled"), ("since", &after)]).await;
    assert_eq!((s, names(&v)), (200, Vec::<String>::new()), "since just after created_at excludes the user");
    let (s, v) = list(&c, addr, &t, &[("status", "disabled"), ("since", &before)]).await;
    assert_eq!((s, names(&v)), (200, vec!["u-disabled".to_string()]), "just before includes it");
    // half-open `[since, until)`: `since` exactly at created_at includes the user, `until` exactly at created_at excludes it
    // (the view shows milliseconds, the column holds microseconds: truncate the column's instant to the shown one).
    let exact = fmt(created.with_timezone(&chrono::Utc));
    let (_, v) = list(&c, addr, &t, &[("status", "disabled"), ("until", &exact)]).await;
    assert!(names(&v).is_empty(), "until is exclusive");
    let (_, v) = list(&c, addr, &t, &[("status", "disabled"), ("until", &after)]).await;
    assert_eq!(names(&v), vec!["u-disabled".to_string()], "until just after includes the user");
}

/// A misspelled parameter is a 400, not a silently unfiltered list.
#[tokio::test]
async fn an_unknown_query_parameter_is_a_400_not_an_unfiltered_list() {
    let (pool, _g, addr, c, t) = setup().await;
    insert_user(&pool, "u-y", None, "pending").await;
    for k in ["staus", "createdafter", "bogus"] {
        let (s, body) = list(&c, addr, &t, &[(k, "pending")]).await;
        assert_eq!((s, body["code"].as_str()), (400, Some("unknown_parameter")), "{k}");
    }
    // positive control: the correctly spelled parameter still works
    let (s, v) = list(&c, addr, &t, &[("status", "pending")]).await;
    assert_eq!((s, names(&v)), (200, vec!["u-y".to_string()]));
}

/// Review Focus 4: a filter that cannot be understood must be a 400, never an unfiltered list.
#[tokio::test]
async fn an_unparseable_filter_is_a_400_not_an_unfiltered_list() {
    let (pool, _g, addr, c, t) = setup().await;
    insert_user(&pool, "u-x", None, "pending").await;
    for (k, v, code) in [
        ("status", "bogus", "invalid_status"),
        ("status", "Pending", "invalid_status"),
        ("status", "", "invalid_status"),
        ("since", "yesterday", "invalid_since"),
        ("until", "2000-01-01", "invalid_until"),
        ("since", "", "invalid_since"),
    ] {
        let (s, body) = list(&c, addr, &t, &[(k, v)]).await;
        assert_eq!((s, body["code"].as_str()), (400, Some(code)), "{k}={v:?}");
    }
    // A raw (unencoded) '+' arrives as a space and must also be refused rather than guessed at.
    let r = c
        .get(format!(
            "http://{addr}/admin/users?since=2000-01-01T00:00:00+02:00"
        ))
        .bearer_auth(&t)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
}

#[tokio::test]
async fn get_user_shows_the_new_fields() {
    let (pool, _g, addr, c, t) = setup().await;
    insert_user(&pool, "solo", None, "pending").await;
    let v: Value = c
        .get(format!("http://{addr}/admin/users/solo"))
        .bearer_auth(&t)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["status"], "pending");
    assert!(v["created_at"].is_string());
}

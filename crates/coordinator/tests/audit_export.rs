//! `GET /admin/audit/authz/export` and the `until` filter of `GET /admin/audit/authz`
//! (docs/specs/2026-12-01-v2-data-governance.md section 7): NDJSON in ascending id order, keyset batches of 1000, the prefix cutoff,
//! `after_id` resumption, every filter, the stream caps, authorization and the start audit row. Real Postgres, a real admin server.
//!
//! Seeded rows are inserted with an old `created_at` (the export leaves rows younger than five seconds for the next pull); the
//! requests of the test itself write young `admin:audit` rows that no assertion depends on (every seeded row has its own resource).

mod common;

use common::{grant_role, http_login};
use kubeclaw_coordinator::admin::AdminState;
use serde_json::Value;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

const PW: &str = "correct-horse-battery-22";

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    addr: std::net::SocketAddr,
    http: reqwest::Client,
    admin: String,
    admin_id: Uuid,
    users: std::collections::HashMap<&'static str, (Uuid, String)>,
}

async fn user(pool: &PgPool, name: &str, hash: &str) -> Uuid {
    sqlx::query_scalar(r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2) RETURNING id"#)
        .bind(name)
        .bind(hash)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn world_with(
    pool: PgPool,
    g: kubeclaw_test_support::Guard,
    tune: impl FnOnce(AdminState) -> AdminState,
) -> W {
    use argon2::password_hash::rand_core::OsRng;
    use argon2::password_hash::{PasswordHasher, SaltString};
    let hash = argon2::Argon2::default()
        .hash_password(PW.as_bytes(), &SaltString::generate(&mut OsRng))
        .unwrap()
        .to_string();
    let admin_id = user(&pool, "root", &hash).await;
    grant_role(&pool, "user", &admin_id.to_string(), "admin", "admin:*").await;
    let mut named = vec![];
    // `r1` and `r2` read the audit log; `plain` holds nothing.
    for (name, read) in [("r1", true), ("r2", true), ("plain", false)] {
        let id = user(&pool, name, &hash).await;
        if read {
            grant_role(&pool, "user", &id.to_string(), "read", "admin:audit").await;
        }
        named.push((name, id));
    }
    let addr = common::spawn_admin_server_tuned(pool.clone(), Default::default(), tune).await;
    let mut users = std::collections::HashMap::new();
    for (name, id) in named {
        users.insert(name, (id, http_login(addr, name, PW).await));
    }
    W {
        admin: http_login(addr, "root", PW).await,
        pool,
        _g: g,
        addr,
        http: reqwest::Client::new(),
        admin_id,
        users,
    }
}

async fn world() -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    world_with(pool, g, |s| s).await
}

/// Seeds `n` rows two hours old, a millisecond apart, each `pad` bytes of reason, and returns the ids ascending.
async fn seed(
    pool: &PgPool,
    principal: Option<Uuid>,
    resource: &str,
    verdict: &str,
    n: i32,
    pad: i32,
    hours_ago: i32,
) -> Vec<i64> {
    sqlx::query_scalar(
        "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, created_at) \
         SELECT $1, 'invoke', $2, $3, 'seed ' || g || repeat('x', $5), now() - make_interval(hours => $6) + make_interval(secs => g * 0.001) \
         FROM generate_series(1, $4) g RETURNING id",
    )
    .bind(principal)
    .bind(resource)
    .bind(verdict)
    .bind(n)
    .bind(pad)
    .bind(hours_ago)
    .fetch_all(pool)
    .await
    .unwrap()
}

fn export_url(w: &W, query: &str) -> String {
    format!("http://{}/admin/audit/authz/export{query}", w.addr)
}

async fn export(w: &W, token: &str, query: &str) -> reqwest::Response {
    w.http
        .get(export_url(w, query))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
}

/// The parsed lines of a successful export.
async fn lines(r: reqwest::Response) -> Vec<Value> {
    assert_eq!(r.status(), 200);
    let body = r.text().await.unwrap();
    assert!(
        body.is_empty() || body.ends_with('\n'),
        "every row ends with a newline"
    );
    body.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn ids(rows: &[Value]) -> Vec<i64> {
    rows.iter().map(|r| r["id"].as_i64().unwrap()).collect()
}

#[tokio::test]
async fn streams_every_row_ascending_in_batches_with_the_list_routes_item_shape() {
    let w = world().await;
    let want = seed(&w.pool, Some(w.admin_id), "seed:all", "allow", 2500, 0, 2).await;
    let r = export(&w, &w.admin, "?resource=seed:all").await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "application/x-ndjson");
    assert_eq!(r.headers()["cache-control"], "no-store");
    assert_eq!(r.headers()["x-content-type-options"], "nosniff");
    let rows = lines(r).await;
    assert_eq!(
        ids(&rows),
        want,
        "three batches, ascending, nothing skipped or repeated"
    );

    // Each line is the list route's item JSON.
    let list: Value = w
        .http
        .get(format!(
            "http://{}/admin/audit/authz?resource=seed:all&limit=1",
            w.addr
        ))
        .bearer_auth(&w.admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let newest = &list["items"][0];
    assert_eq!(newest, rows.last().unwrap());
    assert_eq!(newest["user"]["username"], "root");

    // An empty result is an empty 200 body.
    let r = export(&w, &w.admin, "?resource=seed:none").await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.text().await.unwrap(), "");
}

#[tokio::test]
async fn every_filter_and_after_id_resume() {
    let w = world().await;
    let (r1, _) = &w.users["r1"];
    let a = seed(&w.pool, Some(*r1), "seed:f", "allow", 5, 0, 5).await; // five hours old
    let d = seed(&w.pool, Some(*r1), "seed:f", "deny", 4, 0, 3).await; // three hours old
    let o = seed(&w.pool, Some(w.admin_id), "seed:other", "allow", 3, 0, 3).await;
    let n = seed(&w.pool, None, "seed:f", "allow", 2, 0, 1).await; // no principal, one hour old

    let got = |q: &'static str| {
        let w = &w;
        async move { ids(&lines(export(w, &w.admin, q).await).await) }
    };
    let mut all_f: Vec<i64> = [a.clone(), d.clone(), n.clone()].concat();
    all_f.sort();
    assert_eq!(got("?resource=seed:f").await, all_f);
    assert_eq!(
        got("?resource=seed:f&user=r1").await,
        [a.clone(), d.clone()].concat()
    );
    assert_eq!(got("?resource=seed:f&verdict=deny").await, d);
    assert_eq!(got("?resource=seed:f&user=r1&verdict=allow").await, a);
    assert_eq!(got("?resource=seed:other&user=root").await, o);
    // since is inclusive and until exclusive, on created_at (the 3-hour batches start 3 h minus 1 s..4 s ago).
    let since = (chrono::Utc::now() - chrono::Duration::hours(4)).to_rfc3339();
    let until = (chrono::Utc::now() - chrono::Duration::hours(2)).to_rfc3339();
    let enc = |s: &str| s.replace('+', "%2B");
    assert_eq!(
        got(Box::leak(
            format!("?resource=seed:f&since={}", enc(&since)).into_boxed_str()
        ))
        .await,
        [d.clone(), n.clone()].concat()
    );
    assert_eq!(
        got(Box::leak(
            format!("?resource=seed:f&until={}", enc(&until)).into_boxed_str()
        ))
        .await,
        [a.clone(), d.clone()].concat()
    );
    assert_eq!(
        got(Box::leak(
            format!(
                "?resource=seed:f&since={}&until={}",
                enc(&since),
                enc(&until)
            )
            .into_boxed_str()
        ))
        .await,
        d
    );

    // after_id resumes strictly after the id given.
    let mid = all_f[4];
    let q: &'static str = Box::leak(format!("?resource=seed:f&after_id={mid}").into_boxed_str());
    assert_eq!(got(q).await, all_f[5..].to_vec());
    let q: &'static str =
        Box::leak(format!("?resource=seed:f&after_id={}", all_f.last().unwrap()).into_boxed_str());
    assert_eq!(got(q).await, Vec::<i64>::new());

    // The list route takes `until` with the same meaning (newest first).
    let list: Value = w
        .http
        .get(format!(
            "http://{}/admin/audit/authz?resource=seed:f&until={}&limit=500",
            w.addr,
            enc(&until)
        ))
        .bearer_auth(&w.admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let listed: Vec<i64> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_i64().unwrap())
        .collect();
    let mut expect = [a, d].concat();
    expect.reverse();
    assert_eq!(listed, expect);
    let r = w
        .http
        .get(format!("http://{}/admin/audit/authz?until=nope", w.addr))
        .bearer_auth(&w.admin)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
}

#[tokio::test]
async fn the_prefix_cutoff_keeps_young_rows_and_the_rows_after_them_for_a_later_pull() {
    let w = world().await;
    let old = seed(&w.pool, None, "seed:cut", "allow", 3, 0, 2).await;
    // A young row (now), then an OLD-looking row with a higher id (a transaction that started earlier and committed later).
    let young: i64 = sqlx::query_scalar(
        "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, created_at) VALUES (NULL, 'invoke', 'seed:cut', 'allow', 'young', now()) RETURNING id",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    let late = seed(&w.pool, None, "seed:cut", "allow", 2, 0, 2).await;
    assert!(late[0] > young);

    let first = ids(&lines(export(&w, &w.admin, "?resource=seed:cut").await).await);
    assert_eq!(
        first, old,
        "the young row and everything after it wait (prefix property)"
    );
    // The puller resumes with the last id it saw; once the young row is old enough the rest arrives, in order.
    sqlx::query("UPDATE authz_audit SET created_at = now() - interval '1 minute' WHERE id = $1")
        .bind(young)
        .execute(&w.pool)
        .await
        .unwrap();
    let q = format!("?resource=seed:cut&after_id={}", first.last().unwrap());
    let second = ids(&lines(export(&w, &w.admin, &q).await).await);
    let mut rest = vec![young];
    rest.extend(late);
    assert_eq!(second, rest);
}

#[tokio::test]
async fn the_start_audit_row_records_the_filters_once() {
    let w = world().await;
    seed(&w.pool, None, "seed:aud", "deny", 2, 0, 2).await;
    let rows = lines(
        export(
            &w,
            &w.admin,
            "?resource=seed:aud&verdict=deny&user=r1&after_id=1",
        )
        .await,
    )
    .await;
    assert!(rows.is_empty());
    let r = lines(export(&w, &w.admin, "").await).await;
    assert!(r
        .iter()
        .all(|x| x["resource"] != "audit:export" || x["id"].as_i64().unwrap() > 0));
    let got: Vec<(Option<Uuid>, String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT principal, verb, verdict, via, reason FROM authz_audit WHERE resource = 'audit:export' ORDER BY id",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert_eq!(got.len(), 2, "one row per export, none per batch: {got:?}");
    assert_eq!(
        got[0],
        (
            Some(w.admin_id),
            "read".into(),
            "allow".into(),
            Some("admin".into()),
            "audit export started: since=- until=- after_id=1 user=r1 verdict=deny resource=seed:aud".into()
        )
    );
    assert_eq!(
        got[1].4,
        "audit export started: since=- until=- after_id=- user=- verdict=- resource=-"
    );
}

#[tokio::test]
async fn authorization_and_validation() {
    let w = world().await;
    // 401 without a credential, 403 (naming the grant) with none held, 200 with read on admin:audit alone.
    let r = w.http.get(export_url(&w, "")).send().await.unwrap();
    assert_eq!(r.status(), 401);
    let r = export(&w, &w.users["plain"].1, "").await;
    assert_eq!(r.status(), 403);
    let b: Value = r.json().await.unwrap();
    assert_eq!(
        (
            b["required_permission"].as_str(),
            b["required_verb"].as_str()
        ),
        (Some("admin:audit"), Some("read"))
    );
    assert_eq!(export(&w, &w.users["r1"].1, "").await.status(), 200);
    let none: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE resource = 'audit:export' AND principal = $1",
    )
    .bind(w.users["plain"].0)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(none, 0, "a refused export writes no start row");

    for (q, code) in [
        ("?since=yesterday", 400),
        ("?until=2026-13-45", 400),
        ("?after_id=-3", 400),
        ("?after_id=abc", 400),
        ("?verdict=maybe", 400),
        ("?user=nobody-here", 404),
    ] {
        let r = export(&w, &w.admin, q).await;
        assert_eq!(r.status(), code, "{q}");
        assert!(
            r.json::<Value>().await.unwrap()["code"].is_string(),
            "{q}: an AdminError body"
        );
    }
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE resource = 'audit:export' AND principal = $1",
    )
    .bind(w.admin_id)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(rows, 0, "a rejected export writes no start row either");
}

#[tokio::test]
async fn the_caps_refuse_the_third_stream_of_a_principal_and_the_total() {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let w = world_with(pool, g, |s| s.with_audit_export_caps(3, 2)).await;
    // Big enough that an unread body fills every socket buffer and the stream stays open.
    seed(&w.pool, None, "seed:big", "allow", 60_000, 300, 2).await;
    let q = "?resource=seed:big";
    let (t1, t2, root) = (
        w.users["r1"].1.clone(),
        w.users["r2"].1.clone(),
        w.admin.clone(),
    );
    let a1 = export(&w, &t1, q).await;
    let a2 = export(&w, &t1, q).await;
    assert_eq!((a1.status().as_u16(), a2.status().as_u16()), (200, 200));
    // Per principal: the third of r1 is refused with 429 export_limit.
    let r = export(&w, &t1, q).await;
    assert_eq!(r.status(), 429);
    assert_eq!(
        r.headers().get("retry-after").map(|v| v.to_str().unwrap()),
        Some("5"),
        "a refused export says when to retry"
    );
    assert_eq!(r.json::<Value>().await.unwrap()["code"], "export_limit");
    // Another principal still fits (total 3) ...
    let b1 = export(&w, &t2, q).await;
    assert_eq!(b1.status(), 200);
    // ... and then the total is spent for everyone.
    let r = export(&w, &root, q).await;
    assert_eq!(r.status(), 429);
    assert_eq!(r.json::<Value>().await.unwrap()["code"], "export_limit");
    // A refused request wrote no start row; the three accepted ones did.
    let n: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = 'audit:export'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(n, 3);
    // Dropping a stream frees its slot.
    drop(a1);
    let mut freed = false;
    for _ in 0..50 {
        let r = export(&w, &root, "?resource=seed:none").await;
        if r.status() == 200 {
            freed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(freed, "the permit is released when the response is dropped");
    drop((a2, b1));
}

#[tokio::test]
async fn no_connection_is_held_between_batches() {
    let (seed_pool, g) = kubeclaw_test_support::fresh_db().await;
    // The server gets a pool of ONE connection; the seeding pool is another.
    let one = g
        .connect(
            sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(Duration::from_secs(5)),
        )
        .await;
    let w = world_with(one, g, |s| s).await;
    seed(&seed_pool, None, "seed:big", "allow", 60_000, 300, 2).await;
    // A stalled export (nobody reads its body) must not pin the one connection: other requests still complete.
    let stalled = export(&w, &w.admin, "?resource=seed:big").await;
    assert_eq!(stalled.status(), 200);
    tokio::time::sleep(Duration::from_millis(500)).await;
    for _ in 0..3 {
        let r = tokio::time::timeout(
            Duration::from_secs(4),
            w.http
                .get(format!("http://{}/admin/audit/authz?limit=1", w.addr))
                .bearer_auth(&w.admin)
                .send(),
        )
        .await
        .expect("a request completes while an export is stalled")
        .unwrap();
        assert_eq!(r.status(), 200);
    }
    // The stalled export still delivers everything once read.
    let rows = lines(stalled).await;
    assert_eq!(rows.len(), 60_000);
}

#[tokio::test]
async fn a_revoked_grant_ends_the_body_with_an_error() {
    let w = world().await;
    seed(&w.pool, None, "seed:rev", "allow", 60_000, 300, 2).await;
    let (id, token) = w.users["r1"].clone();
    let r = export(&w, &token, "?resource=seed:rev").await;
    assert_eq!(r.status(), 200);
    // Revoke before the body is read: batches past the socket buffers are never produced.
    sqlx::query("DELETE FROM role_binding WHERE subject_kind = 'user' AND subject_id = $1")
        .bind(id.to_string())
        .execute(&w.pool)
        .await
        .unwrap();
    let mut body = r;
    let mut bytes = 0usize;
    let ended = loop {
        match body.chunk().await {
            Ok(Some(c)) => bytes += c.len(),
            Ok(None) => break Ok(()),
            Err(e) => break Err(e),
        }
    };
    assert!(
        ended.is_err(),
        "the body is aborted, never a silently short success (read {bytes} bytes)"
    );
    assert!(bytes < 60_000 * 300, "{bytes}");
}

#[tokio::test]
async fn after_id_zero_means_from_the_start_and_the_start_row_caps_the_filter_text() {
    let w = world().await;
    let want = seed(&w.pool, None, "seed:zero", "allow", 3, 0, 2).await;
    let rows = lines(export(&w, &w.admin, "?resource=seed:zero&after_id=0").await).await;
    assert_eq!(ids(&rows), want, "0 is the same as no after_id");
    let r = export(&w, &w.admin, "?after_id=-1").await;
    assert_eq!(r.status(), 400);
    assert_eq!(r.json::<Value>().await.unwrap()["code"], "invalid_after_id");

    // A long filter is stored cut to 200 characters (and control characters replaced).
    let long = "r".repeat(900);
    let r = export(&w, &w.admin, &format!("?resource={long}")).await;
    assert_eq!(lines(r).await.len(), 0);
    let reason: String = sqlx::query_scalar(
        "SELECT reason FROM authz_audit WHERE resource = 'audit:export' AND reason LIKE '%rrrr%' ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert!(
        reason.ends_with(&format!("resource={}", "r".repeat(200))),
        "{reason}"
    );
    assert!(reason.len() < 400, "{}", reason.len());
}

#[tokio::test]
async fn a_principal_disabled_mid_export_ends_the_body_with_an_error() {
    let w = world().await;
    seed(&w.pool, None, "seed:dis", "allow", 60_000, 300, 2).await;
    let (id, token) = w.users["r1"].clone();
    let r = export(&w, &token, "?resource=seed:dis").await;
    assert_eq!(r.status(), 200);
    // The grant stays; only the account is disabled before the body is read.
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap();
    let mut body = r;
    let mut bytes = 0usize;
    let ended = loop {
        match body.chunk().await {
            Ok(Some(c)) => bytes += c.len(),
            Ok(None) => break Ok(()),
            Err(e) => break Err(e),
        }
    };
    assert!(
        ended.is_err(),
        "aborted, never a silently short success (read {bytes} bytes)"
    );
    assert!(bytes < 60_000 * 300, "{bytes}");
}

#[tokio::test]
async fn a_client_that_never_reads_is_cut_off_and_its_permit_freed() {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let w = world_with(pool, g, |s| {
        s.with_audit_export_limits(8, 1, Duration::from_millis(300))
    })
    .await;
    seed(&w.pool, None, "seed:stall", "allow", 60_000, 300, 2).await;
    let (_, token) = w.users["r1"].clone();
    let stalled = export(&w, &token, "?resource=seed:stall").await;
    assert_eq!(stalled.status(), 200);
    // One export per principal: while the stalled one holds its permit a second is refused; once it is cut off the permit frees.
    let mut freed = false;
    for _ in 0..100 {
        let r = export(&w, &token, "?resource=seed:none").await;
        if r.status() == 200 {
            freed = true;
            break;
        }
        assert_eq!(r.status(), 429);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        freed,
        "the stalled export released its permit after the send timeout"
    );
    // Reading the stalled body now ends with an error: a truncated export never looks complete.
    let mut body = stalled;
    let ended = loop {
        match body.chunk().await {
            Ok(Some(_)) => {}
            Ok(None) => break Ok(()),
            Err(e) => break Err(e),
        }
    };
    assert!(ended.is_err(), "the cut-off body ends with an error");
}

#[tokio::test]
async fn a_producer_panic_ends_the_body_with_an_error_and_frees_the_permit() {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    // The producer panics before its second batch: the first batch is sent, then the body must end with an error, never cleanly.
    let w = world_with(pool, g, |s| s.with_audit_export_panic_before_batch(1)).await;
    seed(&w.pool, None, "seed:panic", "allow", 2500, 10, 2).await;
    let (_, token) = w.users["r1"].clone();
    let mut body = export(&w, &token, "?resource=seed:panic").await;
    assert_eq!(body.status(), 200);
    let ended = loop {
        match body.chunk().await {
            Ok(Some(_)) => {}
            Ok(None) => break Ok(()),
            Err(e) => break Err(e),
        }
    };
    assert!(
        ended.is_err(),
        "a panicked producer must not look like a complete export"
    );
    // The permit is released (the panicked task dropped it): the principal can open exports again.
    let mut ok = false;
    for _ in 0..50 {
        let r = export(&w, &token, "?resource=seed:none").await;
        if r.status() == 200 {
            ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(ok, "the permit was freed");
}

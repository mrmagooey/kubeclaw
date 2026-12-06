//! The post-restore hold on orphan PVC deletion (docs/specs/2026-12-01-v2-data-governance.md section 9): sweep step (d) with a restore
//! marker, the orphan list and release routes of the admin API, the shared orphan predicate and the gauge. Real Postgres, the Fake
//! runner's PVCs, a real admin server.
//!
//! `kubeclaw_volume_orphan_sweep_held` is process-global: every test takes `SERIAL` for its whole body.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{grant_role, http_login, insert_user, test_deps};
use kubeclaw_coordinator::jobs::fake::FakePvc;
use kubeclaw_coordinator::jobs::{
    FakeJobRunner, VOLUME_CLASS_LABEL, VOLUME_ID_LABEL, VOLUME_LABEL,
};
use kubeclaw_coordinator::task::volume_sweep::sweep_once;
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_store::volume as vol;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const PW: &str = "correct-horse-battery-22";

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    jobs: Arc<FakeJobRunner>,
    deps: Arc<TurnDeps>,
    addr: std::net::SocketAddr,
    http: reqwest::Client,
    admin: String,
    plain: String,
    admin_id: Uuid,
}

async fn world() -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    use argon2::password_hash::rand_core::OsRng;
    use argon2::password_hash::{PasswordHasher, SaltString};
    let hash = argon2::Argon2::default()
        .hash_password(PW.as_bytes(), &SaltString::generate(&mut OsRng))
        .unwrap()
        .to_string();
    let mut ids = vec![];
    for name in ["root", "plain"] {
        let id: Uuid = sqlx::query_scalar(
            r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2) RETURNING id"#,
        )
        .bind(name)
        .bind(&hash)
        .fetch_one(&pool)
        .await
        .unwrap();
        ids.push(id);
    }
    grant_role(&pool, "user", &ids[0].to_string(), "admin", "admin:*").await;
    let jobs = Arc::new(FakeJobRunner::new(Default::default()));
    let mut d = test_deps(pool.clone());
    d.jobs = jobs.clone();
    let addr = common::spawn_admin_server_tuned(pool.clone(), Default::default(), {
        let jobs = jobs.clone();
        move |s| s.with_jobs(jobs)
    })
    .await;
    W {
        admin: http_login(addr, "root", PW).await,
        plain: http_login(addr, "plain", PW).await,
        pool,
        _g: g,
        jobs,
        deps: Arc::new(d),
        addr,
        http: reqwest::Client::new(),
        admin_id: ids[0],
    }
}

fn vid(n: u64) -> Uuid {
    Uuid::from_u128(u128::from(n) << 80)
}

fn name(n: u64) -> String {
    kubeclaw_coordinator::jobs::volume_pvc_name(vid(n))
}

fn pvc(id: Uuid, age_minutes: i64, class: &str) -> FakePvc {
    FakePvc {
        labels: [
            (VOLUME_LABEL.to_string(), "true".to_string()),
            (VOLUME_ID_LABEL.to_string(), id.to_string()),
            (VOLUME_CLASS_LABEL.to_string(), class.to_string()),
        ]
        .into(),
        access_modes: vec!["ReadWriteOnce".into()],
        created: chrono::Utc::now() - chrono::Duration::minutes(age_minutes),
        owned: false,
        deleting: false,
        size: Some("512Mi".into()),
    }
}

async fn hold(w: &W) {
    sqlx::query(
        "INSERT INTO kubeclaw_restore (restored_at, dump) VALUES (now(), 'pg-2026-12-01.dump')",
    )
    .execute(&w.pool)
    .await
    .unwrap();
}

async fn get(w: &W, path: &str, token: Option<&str>) -> (u16, Value) {
    let mut r = w.http.get(format!("http://{}{path}", w.addr));
    if let Some(t) = token {
        r = r.bearer_auth(t);
    }
    let r = r.send().await.unwrap();
    let s = r.status().as_u16();
    (s, r.json().await.unwrap_or(Value::Null))
}

async fn release(w: &W, token: &str, expected: i64) -> (u16, Value) {
    release_with(w, token, json!({ "expected_orphans": expected })).await
}

async fn release_with(w: &W, token: &str, body: Value) -> (u16, Value) {
    let r = w
        .http
        .post(format!("http://{}/admin/volumes/orphans/release", w.addr))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap();
    let s = r.status().as_u16();
    (s, r.json().await.unwrap_or(Value::Null))
}

fn gauge_text() -> String {
    kubeclaw_coordinator::metrics::render_all()
}

#[tokio::test]
async fn an_orphan_is_kept_while_held_and_deleted_after_release_and_the_other_steps_run() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    w.jobs.insert_pvc(&name(1), pvc(vid(1), 60, "scratch"));
    // Steps (a)-(c) run while held: an erasing row's PVC is deleted and the row dropped.
    vol::put_class(
        &w.pool,
        &vol::VolumeClass {
            name: "v_hold".into(),
            scope: "principal".into(),
            size_mib: Some(128),
            storage_class: None,
            idle_days: Some(30),
            claim: None,
            description: String::new(),
        },
    )
    .await
    .unwrap();
    let owner = insert_user(&w.pool, "owner").await;
    let me = Uuid::new_v4();
    let row = vol::create_instance(
        &w.pool,
        Uuid::new_v4(),
        "v_hold",
        owner.0,
        None,
        w.deps.turn_control.volume_caps(),
        me,
        Duration::from_secs(60),
    )
    .await
    .unwrap();
    assert!(vol::mark_provisioned(&w.pool, row.id, me).await.unwrap());
    assert!(vol::release(&w.pool, row.id, me).await.unwrap());
    assert!(vol::mark_erasing(&w.pool, row.id, "operator")
        .await
        .unwrap());
    w.jobs.insert_pvc(&row.pvc_name, pvc(row.id, 60, "v_hold"));
    hold(&w).await;

    let report = sweep_once(&w.deps).await.unwrap();
    assert_eq!(
        (report.rows_deleted, report.orphans_deleted),
        (1, 0),
        "{report:?}"
    );
    assert!(
        w.jobs.pvc(&name(1)).is_some(),
        "the orphan is kept while held"
    );
    assert!(gauge_text().contains("kubeclaw_volume_orphan_sweep_held 1\n"));

    // Release: the count guard passes with the listed count, the next sweep deletes it.
    let (status, body) = release(&w, &w.admin, 1).await;
    assert_eq!(
        (status, &body),
        (200, &json!({ "released": true, "orphans": 1 }))
    );
    assert!(gauge_text().contains("kubeclaw_volume_orphan_sweep_held 0\n"));
    let report = sweep_once(&w.deps).await.unwrap();
    assert_eq!(report.orphans_deleted, 1);
    assert!(w.jobs.pvc(&name(1)).is_none());
    assert!(gauge_text().contains("kubeclaw_volume_orphan_sweep_held 0\n"));

    // One audit row for the release, naming the caller and the count.
    type AuditRow = (Option<Uuid>, String, String, Option<String>, String);
    let rows: Vec<AuditRow> = sqlx::query_as(
        "SELECT principal, verb, verdict, via, reason FROM authz_audit WHERE resource = 'volumes:orphans'",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![(
            Some(w.admin_id),
            "admin".into(),
            "allow".into(),
            Some("admin".into()),
            "restore hold released: expected_orphans=1".into()
        )]
    );
    // The hold is gone: a second release is refused.
    assert_eq!(release(&w, &w.admin, 0).await.0, 409);
}

#[tokio::test]
async fn a_hold_read_error_holds_the_sweep() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    w.jobs.insert_pvc(&name(1), pvc(vid(1), 60, "scratch"));
    // No hold at all: the orphan goes (control).
    let report = sweep_once(&w.deps).await.unwrap();
    assert_eq!(report.orphans_deleted, 1);
    w.jobs.insert_pvc(&name(2), pvc(vid(2), 60, "scratch"));
    sqlx::query("ALTER TABLE kubeclaw_restore RENAME TO kubeclaw_restore_gone")
        .execute(&w.pool)
        .await
        .unwrap();
    let report = sweep_once(&w.deps).await.unwrap();
    assert_eq!(
        report.orphans_deleted, 0,
        "a hold that cannot be read is a hold"
    );
    assert!(w.jobs.pvc(&name(2)).is_some());
    assert!(gauge_text().contains("kubeclaw_volume_orphan_sweep_held 1\n"));
    sqlx::query("ALTER TABLE kubeclaw_restore_gone RENAME TO kubeclaw_restore")
        .execute(&w.pool)
        .await
        .unwrap();
    let report = sweep_once(&w.deps).await.unwrap();
    assert_eq!(report.orphans_deleted, 1);
    assert!(gauge_text().contains("kubeclaw_volume_orphan_sweep_held 0\n"));
}

#[tokio::test]
async fn the_gauge_still_reports_the_hold_when_the_runner_cannot_touch_pvcs() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    hold(&w).await;
    sweep_once(&w.deps).await.unwrap();
    assert!(gauge_text().contains("kubeclaw_volume_orphan_sweep_held 1\n"));
    // Without Kubernetes access the hold is still read: the gauge stays 1 (errata E10), nothing is deleted.
    w.jobs.set_volume_available(false);
    sweep_once(&w.deps).await.unwrap();
    assert!(gauge_text().contains("kubeclaw_volume_orphan_sweep_held 1\n"));
    // Released: the unavailable runner now reports 0, still read from the table.
    w.jobs.set_volume_available(true);
    assert_eq!(release(&w, &w.admin, 0).await.0, 200);
    w.jobs.set_volume_available(false);
    sweep_once(&w.deps).await.unwrap();
    assert!(gauge_text().contains("kubeclaw_volume_orphan_sweep_held 0\n"));
    // A hold read that fails reads as held there too.
    sqlx::query("ALTER TABLE kubeclaw_restore RENAME TO kubeclaw_restore_gone")
        .execute(&w.pool)
        .await
        .unwrap();
    sweep_once(&w.deps).await.unwrap();
    assert!(gauge_text().contains("kubeclaw_volume_orphan_sweep_held 1\n"));
}

#[tokio::test]
async fn release_checks_the_names_hash_and_releases_only_the_marker_it_read() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    w.jobs.insert_pvc(&name(1), pvc(vid(1), 60, "scratch"));
    w.jobs.insert_pvc(&name(2), pvc(vid(2), 60, "scratch"));
    hold(&w).await;
    let (s, list) = get(&w, "/admin/volumes/orphans", Some(&w.admin)).await;
    assert_eq!(s, 200);
    // The hash is of the sorted names joined by newlines.
    let mut names = [name(1), name(2)];
    names.sort();
    let want = {
        use sha2::Digest;
        format!("{:x}", sha2::Sha256::digest(names.join("\n").as_bytes()))
    };
    assert_eq!(list["names_sha256"], want.as_str(), "{list}");

    // A right count with another set of names (one orphan replaced by a different one): refused, nothing released.
    kubeclaw_coordinator::jobs::JobRunner::volume_delete(w.jobs.as_ref(), &name(2))
        .await
        .unwrap();
    w.jobs.insert_pvc(&name(3), pvc(vid(3), 60, "scratch"));
    let (s, b) = release_with(
        &w,
        &w.admin,
        json!({ "expected_orphans": 2, "expected_names_sha256": want }),
    )
    .await;
    assert_eq!(
        (s, b["code"].as_str()),
        (409, Some("orphans_changed")),
        "{b}"
    );
    assert!(vol::restore_hold(&w.pool).await.unwrap().is_some());
    // A bad hash and the right set: the right one releases (and is case-insensitive).
    let (_, list) = get(&w, "/admin/volumes/orphans", Some(&w.admin)).await;
    let now_hash = list["names_sha256"].as_str().unwrap().to_uppercase();
    let (s, _) = release_with(
        &w,
        &w.admin,
        json!({ "expected_orphans": 2, "expected_names_sha256": "0".repeat(64) }),
    )
    .await;
    assert_eq!(s, 409);
    let (s, b) = release_with(
        &w,
        &w.admin,
        json!({ "expected_orphans": 2, "expected_names_sha256": now_hash }),
    )
    .await;
    assert_eq!(s, 200, "{b}");
    assert!(vol::restore_hold(&w.pool).await.unwrap().is_none());
}

#[tokio::test]
async fn a_newer_restore_marker_is_not_released_by_a_release_that_read_the_older_one() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    hold(&w).await;
    let read = vol::restore_hold(&w.pool).await.unwrap().unwrap();
    // A second restore lands after the route read its marker; the store call for the first id releases nothing.
    hold(&w).await;
    assert!(
        !vol::release_restore_hold(&w.pool, kubeclaw_store::PrincipalId(w.admin_id), read.id)
            .await
            .unwrap()
    );
    let still = vol::restore_hold(&w.pool)
        .await
        .unwrap()
        .expect("the newer hold stands");
    assert!(still.id > read.id);
    // The route (which reads the newest itself) releases exactly that one.
    assert_eq!(release(&w, &w.admin, 0).await.0, 200);
    assert!(vol::restore_hold(&w.pool).await.unwrap().is_none());
}

#[tokio::test]
async fn the_list_uses_the_sweeps_predicate_and_shows_the_hold() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    // No hold yet.
    let (status, body) = get(&w, "/admin/volumes/orphans", Some(&w.admin)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["held"], false);
    assert_eq!(body["restored_at"], Value::Null);
    assert_eq!(body["orphans"], json!([]));

    // Young, owned, deleting, a deployment claim, a mismatched name, no id label: none of them is a candidate.
    w.jobs.insert_pvc(&name(2), pvc(vid(2), 1, "scratch"));
    let mut owned = pvc(vid(3), 60, "scratch");
    owned.owned = true;
    w.jobs.insert_pvc(&name(3), owned);
    let mut deleting = pvc(vid(4), 60, "scratch");
    deleting.deleting = true;
    w.jobs.insert_pvc(&name(4), deleting);
    let mut claimed = vol::VolumeClass {
        name: "v_dep".into(),
        scope: "deployment".into(),
        size_mib: None,
        storage_class: None,
        idle_days: None,
        claim: Some(name(5)),
        description: String::new(),
    };
    claimed.description = "claim".into();
    vol::put_class(&w.pool, &claimed).await.unwrap();
    w.jobs.insert_pvc(&name(5), pvc(vid(5), 60, "scratch"));
    w.jobs
        .insert_pvc("kc-vol-aaaaaaaaaaaa", pvc(vid(6), 60, "scratch"));
    // Two orphans, the older first.
    w.jobs.insert_pvc(&name(7), pvc(vid(7), 30, "scratch"));
    w.jobs.insert_pvc(&name(8), pvc(vid(8), 90, "cache"));
    hold(&w).await;

    let (status, body) = get(&w, "/admin/volumes/orphans", Some(&w.admin)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["held"], true);
    assert_eq!(body["dump"], "pg-2026-12-01.dump");
    assert!(body["restored_at"].is_string());
    let items = body["orphans"].as_array().unwrap();
    let names: Vec<_> = items
        .iter()
        .map(|i| i["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, vec![name(8), name(7)]);
    assert_eq!(items[0]["volume_id"], vid(8).to_string());
    assert_eq!(items[0]["class"], "cache");
    assert_eq!(items[0]["size"], "512Mi");
    assert!(items[0]["created_at"].is_string());
    let age = items[0]["age_seconds"].as_i64().unwrap();
    assert!((89 * 60..=91 * 60).contains(&age), "{age}");

    // What the sweep deletes after the release is exactly that list.
    assert_eq!(release(&w, &w.admin, 2).await.0, 200);
    let report = sweep_once(&w.deps).await.unwrap();
    assert_eq!(report.orphans_deleted, 2);
    let mut deleted = w.jobs.volume_deletes();
    deleted.sort();
    let mut want = names.clone();
    want.sort();
    assert_eq!(deleted, want);
}

#[tokio::test]
async fn release_refuses_in_the_documented_order_and_never_releases_blind() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    w.jobs.insert_pvc(&name(1), pvc(vid(1), 60, "scratch"));
    // Nothing held: no_hold, even while the runner is unavailable.
    w.jobs.set_volume_available(false);
    let (s, b) = release(&w, &w.admin, 1).await;
    assert_eq!((s, b["code"].as_str()), (409, Some("no_hold")), "{b}");
    w.jobs.set_volume_available(true);

    hold(&w).await;
    // The runner cannot touch PVCs: 503 volumes_unavailable on release and on the list; the hold stays.
    w.jobs.set_volume_available(false);
    let (s, b) = release(&w, &w.admin, 1).await;
    assert_eq!(
        (s, b["code"].as_str()),
        (503, Some("volumes_unavailable")),
        "{b}"
    );
    let (s, b) = get(&w, "/admin/volumes/orphans", Some(&w.admin)).await;
    assert_eq!(
        (s, b["code"].as_str()),
        (503, Some("volumes_unavailable")),
        "{b}"
    );
    w.jobs.set_volume_available(true);
    assert!(vol::restore_hold(&w.pool).await.unwrap().is_some());

    // A listing failure: 503, and the hold is NOT released (not even for an expected count that happens to be right).
    w.jobs.set_volume_list_fails(true);
    let (s, b) = release(&w, &w.admin, 1).await;
    assert_eq!(
        (s, b["code"].as_str()),
        (503, Some("kubernetes_unavailable")),
        "{b}"
    );
    let (s, b) = release(&w, &w.admin, 0).await;
    assert_eq!(
        (s, b["code"].as_str()),
        (503, Some("kubernetes_unavailable")),
        "{b}"
    );
    let (s, _) = get(&w, "/admin/volumes/orphans", Some(&w.admin)).await;
    assert_eq!(s, 503);
    assert!(
        vol::restore_hold(&w.pool).await.unwrap().is_some(),
        "the hold survived the failed listings"
    );
    // The sweep stays held with a failing listing too.
    sweep_once(&w.deps).await.unwrap();
    assert!(gauge_text().contains("kubeclaw_volume_orphan_sweep_held 1\n"));
    w.jobs.set_volume_list_fails(false);

    // A wrong count: 409 orphans_changed carrying the current count; the hold stays.
    let (s, b) = release(&w, &w.admin, 5).await;
    assert_eq!(
        (s, b["code"].as_str(), b["current"].as_u64()),
        (409, Some("orphans_changed"), Some(1)),
        "{b}"
    );
    assert!(vol::restore_hold(&w.pool).await.unwrap().is_some());
    assert!(w.jobs.pvc(&name(1)).is_some());

    // A body that is not a count is a 400 before anything else.
    for bad in [
        json!({}),
        json!({"expected_orphans": -1}),
        json!({"expected_orphans": "1"}),
        json!({"expected_orphans": 1, "x": 1}),
    ] {
        let r = w
            .http
            .post(format!("http://{}/admin/volumes/orphans/release", w.addr))
            .bearer_auth(&w.admin)
            .json(&bad)
            .send()
            .await
            .unwrap();
        assert!(r.status().is_client_error(), "{bad}: {}", r.status());
    }
    assert!(vol::restore_hold(&w.pool).await.unwrap().is_some());

    // The right count releases.
    assert_eq!(release(&w, &w.admin, 1).await.0, 200);
    assert!(vol::restore_hold(&w.pool).await.unwrap().is_none());
}

#[tokio::test]
async fn the_orphan_routes_are_authorized_and_the_static_route_wins_over_the_class_name() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    hold(&w).await;
    // 401 / 403 on both routes; a failed release changes nothing.
    assert_eq!(get(&w, "/admin/volumes/orphans", None).await.0, 401);
    let (s, b) = get(&w, "/admin/volumes/orphans", Some(&w.plain)).await;
    assert_eq!(
        (
            s,
            b["required_permission"].as_str(),
            b["required_verb"].as_str()
        ),
        (403, Some("admin:volumes"), Some("read"))
    );
    let (s, b) = release(&w, &w.plain, 0).await;
    assert_eq!((s, b["required_verb"].as_str()), (403, Some("admin")));
    let r = w
        .http
        .post(format!("http://{}/admin/volumes/orphans/release", w.addr))
        .json(&json!({"expected_orphans": 0}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    assert!(vol::restore_hold(&w.pool).await.unwrap().is_some());

    // The static route answers for `orphans`; any other name is still a class lookup.
    let (s, b) = get(&w, "/admin/volumes/orphans", Some(&w.admin)).await;
    assert_eq!((s, b["held"].clone()), (200, json!(true)));
    let (s, b) = get(&w, "/admin/volumes/nothing-here", Some(&w.admin)).await;
    assert_eq!((s, b["code"].as_str()), (404, Some("not_found")));
    // The class name is reserved on PUT: the static route takes no body (a body is `400 unexpected_body`), and without one it says
    // `400 invalid_volume`.
    let r = w
        .http
        .put(format!("http://{}/admin/volumes/orphans", w.addr))
        .bearer_auth(&w.admin)
        .json(&json!({"name": "orphans", "scope": "principal", "size_mib": 128}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert_eq!(r.json::<Value>().await.unwrap()["code"], "unexpected_body");
    let r = w
        .http
        .put(format!("http://{}/admin/volumes/orphans", w.addr))
        .bearer_auth(&w.admin)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert_eq!(r.json::<Value>().await.unwrap()["code"], "invalid_volume");
    // And the per-class routes keep working next to it.
    let r = w
        .http
        .put(format!("http://{}/admin/volumes/scratch1", w.addr))
        .bearer_auth(&w.admin)
        .json(&json!({"name": "scratch1", "scope": "principal", "size_mib": 128}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let (s, b) = get(&w, "/admin/volumes/scratch1/instances", Some(&w.admin)).await;
    assert_eq!((s, b["items"].clone()), (200, json!([])));
    // A class that existed under the reserved name before it was reserved can still be deleted.
    vol::put_class(
        &w.pool,
        &vol::VolumeClass {
            name: "orphans".into(),
            scope: "principal".into(),
            size_mib: Some(128),
            storage_class: None,
            idle_days: Some(30),
            claim: None,
            description: String::new(),
        },
    )
    .await
    .unwrap();
    let r = w
        .http
        .delete(format!("http://{}/admin/volumes/orphans", w.addr))
        .bearer_auth(&w.admin)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
}

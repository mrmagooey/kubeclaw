//! Service lifecycle (spec 5.6): backend first, then the row; a failed backend delete leaves a `deleting` row; the reaper converges,
//! including when the owner user disappears in the middle.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::{
    insert_user, seed_fresh_user_secret, seed_service, seed_shared_secret, seed_user_secret,
    SeedService,
};
use kubeclaw_broker::secrets::HostBinding;
use kubeclaw_coordinator::secrets::lifecycle::{
    delete_service, reap_once, spawn_service_reaper_with_interval, LifecycleDeps, LifecycleError,
    ReapReport, BATCH,
};
use kubeclaw_coordinator::secrets::writer::{FakeSecretWriter, SecretWriteError, SecretWriter};
use sqlx::PgPool;
use uuid::Uuid;
use zeroize::Zeroizing;

struct World {
    pool: PgPool,
    writer: Arc<FakeSecretWriter>,
    deps: LifecycleDeps,
    _g: kubeclaw_test_support::Guard,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let writer = Arc::new(FakeSecretWriter::new());
    let deps = LifecycleDeps {
        pool: pool.clone(),
        writer: writer.clone(),
    };
    World {
        pool,
        writer,
        deps,
        _g: g,
    }
}

impl World {
    /// A user-owned service plus its key in the backend and in `secret_meta`.
    async fn own_service(&self, owner: Uuid, name: &str) -> Uuid {
        let id = Uuid::new_v4();
        seed_service(
            &self.pool,
            &SeedService {
                id,
                name,
                owner: Some(owner),
                scope: "per_user",
                status: "active",
                shared_secret: None,
            },
        )
        .await;
        self.key(owner, id).await;
        id
    }
    async fn template(&self, name: &str) -> Uuid {
        let id = Uuid::new_v4();
        seed_service(
            &self.pool,
            &SeedService {
                id,
                name,
                owner: None,
                scope: "per_user",
                status: "active",
                shared_secret: None,
            },
        )
        .await;
        id
    }
    async fn key(&self, owner: Uuid, service: Uuid) {
        seed_user_secret(&self.pool, owner, &service.to_string()).await;
        self.writer.seed(
            Some(owner),
            &service.to_string(),
            "sk-user-key",
            Some(HostBinding {
                host: "api.acme.test".into(),
                port: 443,
            }),
        );
    }
    async fn service_status(&self, id: Uuid) -> Option<String> {
        sqlx::query_scalar("SELECT status FROM service WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .unwrap()
    }
    async fn meta_count(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM secret_meta WHERE owner_user_id IS NOT NULL")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn delete_service_removes_backend_keys_before_the_row() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let id = w.own_service(alice, "crm").await;

    w.writer
        .set_failure(Some(SecretWriteError::Unavailable("backend down".into())));
    let err = delete_service(&w.deps, id).await.unwrap_err();
    assert!(
        matches!(
            err,
            LifecycleError::Backend(SecretWriteError::Unavailable(_))
        ),
        "{err:?}"
    );
    assert_eq!(
        w.service_status(id).await.as_deref(),
        Some("deleting"),
        "a failed backend delete leaves a `deleting` row (never minted), not a vanished one"
    );
    assert_eq!(
        w.meta_count().await,
        1,
        "the metadata row is kept until the backend value is gone"
    );
    assert!(w.writer.contains(Some(alice), &id.to_string()));

    w.writer.set_failure(None);
    delete_service(&w.deps, id).await.unwrap();
    assert_eq!(w.service_status(id).await, None);
    assert_eq!(w.meta_count().await, 0);
    assert!(!w.writer.contains(Some(alice), &id.to_string()));
}

#[tokio::test]
async fn deleting_an_own_service_deletes_its_backend_key_even_without_a_metadata_row() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let id = Uuid::new_v4();
    seed_service(
        &w.pool,
        &SeedService {
            id,
            name: "crm",
            owner: Some(alice),
            scope: "per_user",
            status: "active",
            shared_secret: None,
        },
    )
    .await;
    // A put reached the backend but the metadata upsert never happened.
    w.writer.seed(Some(alice), &id.to_string(), "v", None);
    delete_service(&w.deps, id).await.unwrap();
    assert!(
        !w.writer.contains(Some(alice), &id.to_string()),
        "no backend secret is left behind"
    );
}

#[tokio::test]
async fn deleting_a_template_deletes_every_users_key_and_nobody_elses() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let bob = insert_user(&w.pool, "bob").await.0;
    let tmpl = w.template("crm").await;
    let other = w.template("erp").await;
    w.key(alice, tmpl).await;
    w.key(bob, tmpl).await;
    w.key(alice, other).await;

    delete_service(&w.deps, tmpl).await.unwrap();

    assert!(!w.writer.contains(Some(alice), &tmpl.to_string()));
    assert!(!w.writer.contains(Some(bob), &tmpl.to_string()));
    assert!(
        w.writer.contains(Some(alice), &other.to_string()),
        "another service's key is untouched"
    );
    assert_eq!(w.meta_count().await, 1);
    assert_eq!(w.service_status(tmpl).await, None);
    assert_eq!(w.service_status(other).await.as_deref(), Some("active"));
}

#[tokio::test]
async fn deleting_a_shared_service_never_touches_the_shared_secret() {
    let w = world().await;
    seed_shared_secret(&w.pool, "acme-key").await;
    w.writer.seed(None, "acme-key", "v", None);
    let id = Uuid::new_v4();
    seed_service(
        &w.pool,
        &SeedService {
            id,
            name: "acme",
            owner: None,
            scope: "shared",
            status: "active",
            shared_secret: Some("acme-key"),
        },
    )
    .await;
    delete_service(&w.deps, id).await.unwrap();
    assert!(
        w.writer.contains(None, "acme-key"),
        "shared secrets are removed only by `secret rm`"
    );
    assert!(w.writer.calls().iter().all(|c| c.op != "delete"));
    assert_eq!(w.service_status(id).await, None);
}

#[tokio::test]
async fn deleting_an_unknown_service_is_not_found() {
    let w = world().await;
    assert!(matches!(
        delete_service(&w.deps, Uuid::new_v4()).await,
        Err(LifecycleError::NotFound)
    ));
}

#[tokio::test]
async fn the_reaper_retries_deleting_rows_until_the_backend_recovers() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let id = w.own_service(alice, "crm").await;
    w.writer
        .set_failure(Some(SecretWriteError::Unavailable("down".into())));
    let first = reap_once(&w.deps).await.unwrap();
    assert_eq!(
        first,
        ReapReport::default(),
        "nothing to do: an active row is not the reaper's business"
    );
    assert_eq!(
        w.service_status(id).await.as_deref(),
        Some("active"),
        "an active row is not the reaper's business"
    );

    let _ = delete_service(&w.deps, id).await; // fails, leaves `deleting`
    let tick = reap_once(&w.deps).await.unwrap();
    assert_eq!(tick.failures, 1, "{tick:?}");
    assert_eq!(w.service_status(id).await.as_deref(), Some("deleting"));

    w.writer.set_failure(None);
    let tick = reap_once(&w.deps).await.unwrap();
    assert_eq!(tick.services_deleted, 1, "{tick:?}");
    assert_eq!(w.service_status(id).await, None);
    assert!(!w.writer.contains(Some(alice), &id.to_string()));
}

/// Review focus 4: a user deleted while a reaper retry is pending completes both without panicking and without a backend secret left.
#[tokio::test]
async fn reaper_handles_user_deleted_mid_retry() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let id = w.own_service(alice, "crm").await;
    let template = w.template("erp").await;
    w.key(alice, template).await;

    w.writer
        .set_failure(Some(SecretWriteError::Unavailable("down".into())));
    let _ = delete_service(&w.deps, id).await;
    assert_eq!(w.service_status(id).await.as_deref(), Some("deleting"));

    // The user disappears while the retry is pending.
    sqlx::query(r#"DELETE FROM "user" WHERE id = $1"#)
        .bind(alice)
        .execute(&w.pool)
        .await
        .expect("the schema has no owner foreign key (migration 0034), so a user with services can be deleted");

    w.writer.set_failure(None);
    let tick = reap_once(&w.deps)
        .await
        .expect("the tick must complete, not fail or panic");
    assert_eq!(tick.failures, 0, "{tick:?}");
    assert_eq!(
        w.service_status(id).await,
        None,
        "the deleting row completed"
    );
    assert!(
        !w.writer.contains(Some(alice), &id.to_string()),
        "its backend key is gone"
    );
    assert!(
        !w.writer.contains(Some(alice), &template.to_string()),
        "the deleted user's key on a template is gone too"
    );
    assert_eq!(w.meta_count().await, 0);
    assert_eq!(w.writer.held_count(), 0, "no backend secret is left behind");
    assert_eq!(
        w.service_status(template).await.as_deref(),
        Some("active"),
        "the template itself stays"
    );
}

#[tokio::test]
async fn the_reaper_removes_a_deleted_users_services_and_keys_backend_first() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let a = w.own_service(alice, "crm").await;
    let b = w.own_service(alice, "erp").await;
    sqlx::query(r#"DELETE FROM "user" WHERE id = $1"#)
        .bind(alice)
        .execute(&w.pool)
        .await
        .unwrap();

    // Backend down: nothing may disappear from Postgres while the backend still holds a value.
    w.writer
        .set_failure(Some(SecretWriteError::Unavailable("down".into())));
    let tick = reap_once(&w.deps).await.unwrap();
    // Phase (b) (the vanished user's two services) stops after its first Unavailable answer; phase (c) (their old keys) is a
    // separate phase and stops after its own first one.
    assert_eq!(tick.failures, 2, "one per phase, not one per row: {tick:?}");
    assert_eq!(
        w.writer.calls().iter().filter(|c| c.op == "delete").count(),
        2
    );
    assert!(w.writer.contains(Some(alice), &a.to_string()));
    assert!(w.service_status(a).await.is_some() && w.service_status(b).await.is_some());

    w.writer.set_failure(None);
    reap_once(&w.deps).await.unwrap();
    assert_eq!(w.service_status(a).await, None);
    assert_eq!(w.service_status(b).await, None);
    assert_eq!(w.writer.held_count(), 0);
    assert_eq!(w.meta_count().await, 0);
}

#[tokio::test]
async fn the_reaper_removes_user_keys_whose_service_no_longer_exists() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let gone = Uuid::new_v4(); // a service that was deleted by hand / by a crash between steps
    w.key(alice, gone).await;
    let tick = reap_once(&w.deps).await.unwrap();
    assert_eq!(tick.orphan_secrets, 1, "{tick:?}");
    assert!(!w.writer.contains(Some(alice), &gone.to_string()));
    assert_eq!(w.meta_count().await, 0);
}

#[tokio::test]
async fn the_reaper_leaves_live_rows_alone() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let id = w.own_service(alice, "crm").await;
    seed_shared_secret(&w.pool, "acme-key").await;
    w.writer.seed(None, "acme-key", "v", None);
    let tick = reap_once(&w.deps).await.unwrap();
    assert_eq!(
        (
            tick.services_deleted,
            tick.orphan_services,
            tick.orphan_secrets,
            tick.failures
        ),
        (0, 0, 0, 0)
    );
    assert!(w.writer.contains(Some(alice), &id.to_string()));
    assert!(w.writer.contains(None, "acme-key"));
    assert_eq!(w.service_status(id).await.as_deref(), Some("active"));
}

#[tokio::test]
async fn the_spawned_reaper_converges_on_its_own() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let id = w.own_service(alice, "crm").await;
    w.writer
        .set_failure(Some(SecretWriteError::Unavailable("down".into())));
    let _ = delete_service(&w.deps, id).await;
    let handle = spawn_service_reaper_with_interval(
        w.deps.clone(),
        kubeclaw_coordinator::leader::LeaderGate::always(),
        Duration::from_millis(50),
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        w.service_status(id).await.as_deref(),
        Some("deleting"),
        "still failing, still retrying"
    );
    w.writer.set_failure(None);
    let mut done = false;
    for _ in 0..100 {
        if w.service_status(id).await.is_none() {
            done = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    handle.abort();
    assert!(done, "the reaper never completed the delete");
    assert_eq!(w.writer.held_count(), 0);
}

/// A writer whose first `delete` panics, then behaves.
struct PanicOnce {
    inner: FakeSecretWriter,
    calls: AtomicUsize,
}

#[async_trait]
impl SecretWriter for PanicOnce {
    async fn put(
        &self,
        owner: Option<Uuid>,
        key: &str,
        value: Zeroizing<String>,
        binding: Option<HostBinding>,
    ) -> Result<u64, SecretWriteError> {
        self.inner.put(owner, key, value, binding).await
    }
    async fn delete(&self, owner: Option<Uuid>, key: &str) -> Result<(), SecretWriteError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            panic!("injected writer panic");
        }
        self.inner.delete(owner, key).await
    }
}

#[tokio::test]
async fn a_panicking_tick_does_not_kill_the_reaper_loop() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await.0;
    let id = Uuid::new_v4();
    seed_service(
        &pool,
        &SeedService {
            id,
            name: "crm",
            owner: Some(alice),
            scope: "per_user",
            status: "deleting",
            shared_secret: None,
        },
    )
    .await;
    let writer = Arc::new(PanicOnce {
        inner: FakeSecretWriter::new(),
        calls: AtomicUsize::new(0),
    });
    let deps = LifecycleDeps {
        pool: pool.clone(),
        writer: writer.clone(),
    };
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let handle = spawn_service_reaper_with_interval(
        deps,
        kubeclaw_coordinator::leader::LeaderGate::always(),
        Duration::from_millis(50),
    );
    let mut gone = false;
    for _ in 0..100 {
        let row: Option<String> = sqlx::query_scalar("SELECT status FROM service WHERE id = $1")
            .bind(id)
            .fetch_optional(&pool)
            .await
            .unwrap();
        if row.is_none() {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    handle.abort();
    std::panic::set_hook(prev);
    assert!(
        gone,
        "the loop must survive the first panicking tick and finish the delete on the next"
    );
    assert!(writer.calls.load(Ordering::SeqCst) >= 2);
}

/// Fails (`Refused`, not `Unavailable`) for one poisoned owner, succeeds for everyone else; counts calls.
struct PoisonOwner {
    inner: FakeSecretWriter,
    poison: Uuid,
}

#[async_trait]
impl SecretWriter for PoisonOwner {
    async fn put(
        &self,
        owner: Option<Uuid>,
        key: &str,
        value: Zeroizing<String>,
        binding: Option<HostBinding>,
    ) -> Result<u64, SecretWriteError> {
        self.inner.put(owner, key, value, binding).await
    }
    async fn delete(&self, owner: Option<Uuid>, key: &str) -> Result<(), SecretWriteError> {
        if owner == Some(self.poison) {
            return Err(SecretWriteError::Refused("poisoned".into()));
        }
        self.inner.delete(owner, key).await
    }
}

#[tokio::test]
async fn more_than_a_batch_of_failing_rows_do_not_starve_a_healthy_row() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let poison = insert_user(&pool, "poison").await.0;
    let healthy_owner = insert_user(&pool, "healthy").await.0;
    let writer = Arc::new(PoisonOwner {
        inner: FakeSecretWriter::new(),
        poison,
    });
    let deps = LifecycleDeps {
        pool: pool.clone(),
        writer: writer.clone(),
    };
    for i in 0..(BATCH + 5) {
        let id = Uuid::new_v4();
        seed_service(
            &pool,
            &SeedService {
                id,
                name: &format!("p{i}"),
                owner: Some(poison),
                scope: "per_user",
                status: "deleting",
                shared_secret: None,
            },
        )
        .await;
        seed_user_secret(&pool, poison, &id.to_string()).await;
    }
    let healthy = Uuid::new_v4();
    seed_service(
        &pool,
        &SeedService {
            id: healthy,
            name: "ok",
            owner: Some(healthy_owner),
            scope: "per_user",
            status: "deleting",
            shared_secret: None,
        },
    )
    .await;
    seed_user_secret(&pool, healthy_owner, &healthy.to_string()).await;
    writer
        .inner
        .seed(Some(healthy_owner), &healthy.to_string(), "v", None);

    let first = reap_once(&deps).await.unwrap();
    assert_eq!(
        (first.services_deleted, first.failures),
        (0, BATCH as usize),
        "{first:?}"
    );
    let second = reap_once(&deps).await.unwrap();
    assert_eq!(
        second.services_deleted, 1,
        "the healthy row got its turn on the second tick: {second:?}"
    );
    assert_eq!(
        second.failures,
        BATCH as usize - 1,
        "the batch is the 5 never-tried poison rows, the healthy row, then the least recently tried: {second:?}"
    );
    let left: Option<String> = sqlx::query_scalar("SELECT status FROM service WHERE id = $1")
        .bind(healthy)
        .fetch_optional(&pool)
        .await
        .unwrap();
    assert_eq!(left, None);
    assert!(!writer
        .inner
        .contains(Some(healthy_owner), &healthy.to_string()));
}

#[tokio::test]
async fn a_backend_down_tick_makes_one_delete_call_per_phase() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let gone = insert_user(&w.pool, "gone").await.0;
    // Phase (a): three `deleting` services of a live user, each with a key.
    for i in 0..3 {
        let id = Uuid::new_v4();
        seed_service(
            &w.pool,
            &SeedService {
                id,
                name: &format!("d{i}"),
                owner: Some(alice),
                scope: "per_user",
                status: "deleting",
                shared_secret: None,
            },
        )
        .await;
        w.key(alice, id).await;
    }
    // Phase (b): three active services of a user that is about to vanish.
    for i in 0..3 {
        w.own_service(gone, &format!("o{i}")).await;
    }
    sqlx::query(r#"DELETE FROM "user" WHERE id = $1"#)
        .bind(gone)
        .execute(&w.pool)
        .await
        .unwrap();
    // Phase (c): three old keys whose service never existed.
    for _ in 0..3 {
        w.key(alice, Uuid::new_v4()).await;
    }
    w.writer
        .set_failure(Some(SecretWriteError::Unavailable("down".into())));
    let tick = reap_once(&w.deps).await.unwrap();
    let deletes = w.writer.calls().iter().filter(|c| c.op == "delete").count();
    assert_eq!(deletes, 3, "one call per phase, not one per row: {tick:?}");
    assert_eq!(tick.failures, 3, "{tick:?}");
}

#[tokio::test]
async fn a_fresh_stray_key_is_not_swept_but_an_old_one_is() {
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let old_svc = Uuid::new_v4();
    let fresh_svc = Uuid::new_v4();
    // Neither service row exists. The fresh key models "key written, service row not yet committed".
    seed_user_secret(&w.pool, alice, &old_svc.to_string()).await;
    w.writer.seed(Some(alice), &old_svc.to_string(), "v", None);
    seed_fresh_user_secret(&w.pool, alice, &fresh_svc.to_string()).await;
    w.writer
        .seed(Some(alice), &fresh_svc.to_string(), "v", None);
    let tick = reap_once(&w.deps).await.unwrap();
    assert_eq!(tick.orphan_secrets, 1, "{tick:?}");
    assert!(!w.writer.contains(Some(alice), &old_svc.to_string()));
    assert!(
        w.writer.contains(Some(alice), &fresh_svc.to_string()),
        "inside the grace window"
    );
    assert_eq!(w.meta_count().await, 1);
}

/// F1: on the `file` backend the broker answers every delete with 409 `backend_read_only`. Nothing is stored there, so the delete
/// must complete (metadata and row removed) instead of sticking in `deleting` forever.
async fn read_only_world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let writer = Arc::new(FakeSecretWriter::read_only());
    let deps = LifecycleDeps {
        pool: pool.clone(),
        writer: writer.clone(),
    };
    World {
        pool,
        writer,
        deps,
        _g: g,
    }
}

async fn service_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM service")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn f1_file_backend_delete_of_an_own_service_completes_and_frees_the_name() {
    let w = read_only_world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let id = w.own_service(alice, "crm").await;

    delete_service(&w.deps, id)
        .await
        .expect("a read-only backend holds nothing, so the delete must complete");
    assert_eq!(w.service_status(id).await, None, "the row is gone");
    assert_eq!(w.meta_count().await, 0, "the metadata row is gone");
    // The name is reusable and the per-user count is back to zero.
    w.own_service(alice, "crm").await;
    assert_eq!(service_count(&w.pool).await, 1);
}

#[tokio::test]
async fn f1_file_backend_delete_of_a_template_clears_every_users_metadata() {
    let w = read_only_world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let bob = insert_user(&w.pool, "bob").await.0;
    let t = w.template("crm-template").await;
    w.key(alice, t).await;
    w.key(bob, t).await;

    delete_service(&w.deps, t).await.unwrap();
    assert_eq!(w.service_status(t).await, None);
    assert_eq!(w.meta_count().await, 0);
}

#[tokio::test]
async fn f1_file_backend_reaper_finishes_deleting_rows_and_stops_retrying() {
    let w = read_only_world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let id = w.own_service(alice, "crm").await;
    sqlx::query("UPDATE service SET status = 'deleting' WHERE id = $1")
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap();

    let first = reap_once(&w.deps).await.unwrap();
    assert_eq!(first.services_deleted, 1, "{first:?}");
    assert_eq!(first.failures, 0, "{first:?}");
    assert_eq!(w.service_status(id).await, None);
    let second = reap_once(&w.deps).await.unwrap();
    assert_eq!(
        second,
        ReapReport::default(),
        "nothing left to retry: {second:?}"
    );
}

#[tokio::test]
async fn f1_file_backend_user_delete_cascade_completes() {
    let w = read_only_world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let id = w.own_service(alice, "crm").await;
    sqlx::query(r#"DELETE FROM "user" WHERE id = $1"#)
        .bind(alice)
        .execute(&w.pool)
        .await
        .unwrap();

    let report = reap_once(&w.deps).await.unwrap();
    assert_eq!(report.failures, 0, "{report:?}");
    assert_eq!(w.service_status(id).await, None);
    assert_eq!(w.meta_count().await, 0);
}

#[tokio::test]
async fn f1_file_backend_stray_key_sweep_removes_metadata() {
    let w = read_only_world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    // A user key whose service row never existed, older than the grace window.
    let key = Uuid::new_v4().to_string();
    seed_fresh_user_secret(&w.pool, alice, &key).await;
    sqlx::query("UPDATE secret_meta SET updated_at = now() - interval '1 hour' WHERE key = $1")
        .bind(&key)
        .execute(&w.pool)
        .await
        .unwrap();

    let report = reap_once(&w.deps).await.unwrap();
    assert_eq!(report.failures, 0, "{report:?}");
    assert_eq!(report.orphan_secrets, 1, "{report:?}");
    assert_eq!(w.meta_count().await, 0);
}

#[tokio::test]
async fn f1_other_backend_errors_still_leave_the_row_deleting() {
    // The ruling covers ONLY `ReadOnlyBackend`; a refusal is still a failure to retry.
    let w = world().await;
    let alice = insert_user(&w.pool, "alice").await.0;
    let id = w.own_service(alice, "crm").await;
    w.writer
        .set_failure(Some(SecretWriteError::Refused("nope".into())));
    assert!(delete_service(&w.deps, id).await.is_err());
    assert_eq!(w.service_status(id).await.as_deref(), Some("deleting"));
}

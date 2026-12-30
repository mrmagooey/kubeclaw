//! Shared Postgres fixture for the workspace's integration tests.
//!
//! ONE container per test-binary process (started lazily on first use, on
//! tmpfs with durability off), migrated ONCE into a template database; every
//! test then gets its own database cloned from that template
//! (`CREATE DATABASE .. TEMPLATE ..`). A test sees exactly what a
//! container-per-test fixture gave it -- a private, fully migrated, empty
//! database that it may freely alter/drop/rename inside -- for a fraction of
//! the cost (no `docker run`, no migrations per test).
//!
//! What each test gets: `fresh_db*` clones the migrated template (tables,
//! triggers, functions, sequences, `pgcrypto`, rows, `search_path` and
//! advisory locks are all per-database). `empty_db*` clones `template0`
//! instead: no tables and no extensions, for tests that apply (partial)
//! migrations themselves.
//!
//! What is NOT isolated: server-wide state. Roles and tablespaces are
//! cluster-wide; `pg_locks`, `pg_stat_activity` and `pg_database` show every
//! concurrently running test's databases, so scope such queries to this
//! database: `pg_stat_activity` with `datname = current_database()`, or
//! `pg_locks` with `database = (SELECT oid FROM pg_database WHERE datname =
//! current_database())` for advisory locks only (a row-lock waiter waits on a
//! `transactionid` lock whose `database` is NULL). To wait for a lock waiter,
//! use [`locks::waiting`];
//! `ALTER SYSTEM` and other server settings, restarts and connection slots
//! are shared too. A test that needs server-level configuration, its own
//! roles, or a server restart must keep a dedicated container instead.
//!
//! Requirements: a LOCAL Docker daemon. The container port is mapped on
//! 127.0.0.1 and the orphan reaper keys on the host pid plus pid-namespace
//! labels, so a remote or shared `DOCKER_HOST` is unsupported. The first run
//! pulls `postgres:16-alpine`. If Docker is unavailable, every Postgres-backed
//! test fails fast with the memoised startup error (there is no skip mode).
//!
//! Environment variables:
//! - `KUBECLAW_TEST_PG_TRACE` (any value): print startup timings and failed
//!   database drops to stderr.
//! - `KUBECLAW_TEST_PG_KEEP_DBS` (any value): never drop test databases, so a
//!   failed test's database stays inspectable until the container is removed
//!   at process exit.
//! - `KUBECLAW_TEST_PG_STRATEGY` (default `file_copy`): the `CREATE DATABASE`
//!   clone `STRATEGY`; set `wal_log` to use that strategy instead.
//!
//! Container cleanup: testcontainers 0.23 has no reaper (Ryuk), and a
//! `static` is never dropped, so this crate removes its own container from
//! a `libc::atexit` hook, and at startup removes containers left behind by
//! dead processes (a SIGKILLed/timed-out run), identified by a pid label.
//!
//! Operational notes:
//! - The orphan reaper is Linux-only (it checks `/proc/<pid>`), and only
//!   reaps containers carrying OUR pid-namespace label, so a run in another
//!   pid namespace sharing the same Docker daemon is never touched. Containers
//!   with a foreign or absent namespace label are never reaped (no age-based
//!   fallback; remove those by hand).
//! - Ctrl-C / SIGTERM kill the test process without running `atexit`; the
//!   container is then left for the next run's reaper.
//! - One container per *process*: a runner that executes each test in its own
//!   process (e.g. nextest's default) starts one container per test and loses
//!   most of the speed-up.
//! - Callers of the `*_url` functions must keep the [`Guard`] alive until
//!   their own pool/connection/subprocess is finished with the database.

pub mod fixtures;
pub mod locks;
pub mod ports;
pub mod vault;

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{Connection, PgConnection, PgPool};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Duration;
use testcontainers::core::Mount;
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, ImageExt};
use testcontainers_modules::postgres::Postgres;

const TEMPLATE: &str = "kc_template";
/// Matches production (deploy/base/postgres.yaml).
#[doc(hidden)]
pub const IMAGE_TAG: &str = "16-alpine";
/// Public only so `tests/reaper.rs` can label containers; not a stable API.
#[doc(hidden)]
pub const PID_LABEL: &str = "kubeclaw.test-support.pid";
/// Public only for `tests/reaper.rs`.
#[doc(hidden)]
pub const NS_LABEL: &str = "kubeclaw.test-support.pidns";

/// Identity of this process's pid namespace (falls back to the hostname).
#[doc(hidden)]
pub fn pid_namespace() -> String {
    std::fs::read_link("/proc/self/ns/pid")
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|_| std::fs::read_to_string("/etc/hostname").map(|h| h.trim().to_string()))
        .unwrap_or_else(|_| "unknown".to_string())
}

fn trace_on() -> bool {
    std::env::var_os("KUBECLAW_TEST_PG_TRACE").is_some()
}

struct Server {
    /// `postgres://postgres:postgres@127.0.0.1:{port}` -- no database part.
    base: String,
    /// Background runtime that outlives every `#[tokio::test]` runtime; used
    /// for the fire-and-forget database drops.
    rt: tokio::runtime::Runtime,
    _container: ContainerAsync<Postgres>,
}

static SERVER: OnceLock<Result<Server, String>> = OnceLock::new();
static CONTAINER_ID: OnceLock<String> = OnceLock::new();
static NEXT: AtomicU64 = AtomicU64::new(0);

extern "C" fn remove_container_at_exit() {
    if let Some(id) = CONTAINER_ID.get() {
        let _ = std::process::Command::new("docker")
            .args(["rm", "-f", "-v", id])
            .output();
    }
}

/// Removes fixture containers whose owning test process is gone (Linux only;
/// same pid namespace only).
#[doc(hidden)]
pub fn reap_orphans() {
    reap_orphans_in(&pid_namespace());
}

#[doc(hidden)]
pub fn reap_orphans_in(ns: &str) {
    // No `-q`: Docker ignores `--format` when `--quiet` is set.
    let Ok(out) = std::process::Command::new("docker")
        .args([
            "ps",
            "-a",
            "--filter",
            &format!("label={PID_LABEL}"),
            "--format",
            &format!("{{{{.ID}}}} {{{{.Label \"{PID_LABEL}\"}}}} {{{{.Label \"{NS_LABEL}\"}}}}"),
        ])
        .output()
    else {
        return;
    };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        // The namespace id contains no whitespace ("pid:[4026531836]").
        let mut it = line.split_whitespace();
        if let (Some(id), Some(pid), Some(their_ns)) = (it.next(), it.next(), it.next()) {
            if their_ns == ns && !std::path::Path::new(&format!("/proc/{pid}")).exists() {
                let _ = std::process::Command::new("docker")
                    .args(["rm", "-f", "-v", id])
                    .output();
            }
        }
    }
}

async fn admin_conn(base: &str) -> PgConnection {
    let opts: PgConnectOptions = format!("{base}/postgres").parse().expect("parse url");
    let mut last = None;
    for _ in 0..300 {
        match PgConnection::connect_with(&opts).await {
            Ok(c) => return c,
            Err(e) => {
                last = Some(e);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
    panic!(
        "connect to test postgres (container {:?}): {:?}",
        CONTAINER_ID.get(),
        last
    );
}

async fn start() -> Server {
    let t0 = std::time::Instant::now();
    let tr = |m: &str| {
        if trace_on() {
            eprintln!("[pg {:?}] {m}", t0.elapsed());
        }
    };
    reap_orphans();
    let container = Postgres::default()
        .with_tag(IMAGE_TAG)
        // PGDATA on tmpfs + durability off: this database is disposable.
        .with_mount(Mount::tmpfs_mount("/var/lib/postgresql/data"))
        .with_label(PID_LABEL, std::process::id().to_string())
        .with_label(NS_LABEL, pid_namespace())
        .with_cmd([
            "postgres",
            "-c",
            "fsync=off",
            "-c",
            "synchronous_commit=off",
            "-c",
            "full_page_writes=off",
            // Many tests x default sqlx pool (10) can exceed the stock 100.
            "-c",
            "max_connections=1000",
        ])
        .start()
        .await
        .expect("start postgres container (is Docker running and postgres:16-alpine pullable?)");
    tr("container started");
    CONTAINER_ID.set(container.id().to_string()).ok();
    unsafe {
        libc::atexit(remove_container_at_exit);
    }
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .expect("mapped port");
    let base = format!("postgres://postgres:postgres@127.0.0.1:{port}");

    let mut admin = admin_conn(&base).await;
    sqlx::query(&format!(r#"CREATE DATABASE "{TEMPLATE}""#))
        .execute(&mut admin)
        .await
        .expect("create template database");
    tr("admin connected");
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&format!("{base}/{TEMPLATE}"))
        .await
        .expect("connect to template database");
    kubeclaw_store::run_migrations(&pool)
        .await
        .expect("migrate template database");
    tr("migrated");
    // CREATE DATABASE .. TEMPLATE fails while anything is connected to the
    // template, so close the pool and wait for the backend to be gone.
    pool.close().await;
    for _ in 0..100 {
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE datname = $1")
            .bind(TEMPLATE)
            .fetch_one(&mut admin)
            .await
            .expect("count template connections");
        if n == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tr("template ready");
    Server {
        base,
        rt: tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("background runtime"),
        _container: container,
    }
}

/// Runs `f` on its own thread (once), memoising success OR failure so a
/// failed init is not retried by every later test.
fn run_memo<T: Send + 'static>(
    cell: &'static OnceLock<Result<T, String>>,
    f: impl FnOnce() -> T + Send + 'static,
) -> &'static T {
    let r = cell.get_or_init(|| {
        std::thread::spawn(f).join().map_err(|p| {
            p.downcast_ref::<String>()
                .cloned()
                .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_else(|| "non-string panic".to_string())
        })
    });
    match r {
        Ok(v) => v,
        Err(m) => panic!("shared postgres fixture failed to start (Docker/image/startup): {m}"),
    }
}

fn server() -> &'static Server {
    // Own thread + runtime: callers are inside their own (possibly
    // current-thread) `#[tokio::test]` runtime, which must not be
    // `block_on`-ed, and which will be dropped long before the
    // container's client connection should be.
    run_memo(&SERVER, || {
        let r = std::panic::catch_unwind(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("init runtime")
                .block_on(start())
        });
        match r {
            Ok(s) => s,
            Err(p) => {
                // A container started before the failure must not leak.
                remove_container_at_exit();
                std::panic::resume_unwind(p)
            }
        }
    })
}

/// A private database on the shared server. Dropping it removes the
/// database (best effort, asynchronous; the container is removed at process
/// exit regardless). Keep it alive for as long as the test uses the pool.
pub struct Guard {
    name: String,
    url: String,
}

impl Guard {
    /// Connection URL of this database (hand it to a subprocess if needed).
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Opens a pool on this database with the given options, plus the production pool's connection check
    /// (`kubeclaw_store::pool::guard`), so every test pool built here runs the way the coordinator's does.
    pub async fn connect(&self, opts: PgPoolOptions) -> PgPool {
        kubeclaw_store::pool::guard(opts)
            .connect(&self.url)
            .await
            .expect("connect to test database")
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if std::env::var_os("KUBECLAW_TEST_PG_KEEP_DBS").is_some() {
            return;
        }
        let name = std::mem::take(&mut self.name);
        let s = server();
        s.rt.spawn(async move {
            let mut c = admin_conn(&s.base).await;
            // Pools the test still holds would block the drop; evict them.
            let _ = sqlx::query(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1",
            )
            .bind(&name)
            .execute(&mut c)
            .await;
            if let Err(e) = sqlx::query(&format!(r#"DROP DATABASE IF EXISTS "{name}""#))
                .execute(&mut c)
                .await
            {
                if trace_on() {
                    eprintln!("[pg] DROP DATABASE {name} failed: {e}");
                }
            }
        });
    }
}

async fn clone_from(template: &str) -> Guard {
    let s = server();
    let name = format!("kc_t{}", NEXT.fetch_add(1, Ordering::Relaxed));
    let mut c = admin_conn(&s.base).await;
    // PG15+ defaults to wal_log; file_copy measured ~6% faster on the
    // prototype binaries (admin_registry, 12 threads: 17.7 s vs 18.9 s).
    // Override with KUBECLAW_TEST_PG_STRATEGY=wal_log.
    let strategy =
        std::env::var("KUBECLAW_TEST_PG_STRATEGY").unwrap_or_else(|_| "file_copy".into());
    let strategy = format!(" STRATEGY {strategy}");
    let sql = format!(r#"CREATE DATABASE "{name}" TEMPLATE "{template}"{strategy}"#);
    let mut tries = 0;
    loop {
        match sqlx::query(&sql).execute(&mut c).await {
            Ok(_) => break,
            // 55006 object_in_use: the template still has a lingering backend.
            Err(sqlx::Error::Database(e))
                if e.code().as_deref() == Some("55006") && tries < 100 =>
            {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => panic!("create test database: {e}"),
        }
    }
    Guard {
        url: format!("{}/{name}", s.base),
        name,
    }
}

/// A fresh, fully migrated database (URL + guard, no pool).
pub async fn fresh_db_url() -> (String, Guard) {
    let g = clone_from(TEMPLATE).await;
    (g.url.clone(), g)
}

/// A fresh, fully migrated database with a default pool.
pub async fn fresh_db() -> (PgPool, Guard) {
    fresh_db_with(PgPoolOptions::new()).await
}

/// As [`fresh_db`], with caller-chosen pool options (e.g. `max_connections`).
pub async fn fresh_db_with(opts: PgPoolOptions) -> (PgPool, Guard) {
    let g = clone_from(TEMPLATE).await;
    let pool = g.connect(opts).await;
    (pool, g)
}

/// A fresh, completely EMPTY database (cloned from `template0`: no tables,
/// no extensions) for tests that apply migrations themselves.
pub async fn empty_db_url() -> (String, Guard) {
    let g = clone_from("template0").await;
    (g.url.clone(), g)
}

/// As [`empty_db_url`], with a pool.
pub async fn empty_db_with(opts: PgPoolOptions) -> (PgPool, Guard) {
    let g = clone_from("template0").await;
    let pool = g.connect(opts).await;
    (pool, g)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn a_failed_init_is_memoised_and_every_caller_panics_with_the_cause() {
        static CELL: OnceLock<Result<u8, String>> = OnceLock::new();
        static RUNS: AtomicUsize = AtomicUsize::new(0);
        let call = || {
            std::panic::catch_unwind(|| {
                run_memo(&CELL, || {
                    RUNS.fetch_add(1, Ordering::SeqCst);
                    panic!("boom: docker unreachable")
                })
            })
        };
        for _ in 0..3 {
            let e = call().unwrap_err();
            let m = e.downcast_ref::<String>().unwrap();
            assert!(
                m.contains("boom: docker unreachable") && m.contains("Docker"),
                "{m}"
            );
        }
        assert_eq!(RUNS.load(Ordering::SeqCst), 1, "init must run exactly once");
    }
}
